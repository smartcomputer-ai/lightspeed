// Formatted SQL uses internal schema fragments; request values use bind parameters.
use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use harness::storage::{AssignmentEvent, DisplayNameSource, SessionActivity, SessionEngine};
use harness::{
    BlobRef, event_kind,
    session::{
        EventSeq, SessionId, SessionPosition, StoredEvent, StoredSessionEntry,
        UncommittedStoredEvent,
    },
    storage::{
        AdvanceSessionCheckpoint, AppendSessionEvents, AppendSessionEventsResult,
        CreateClonedSession, CreateForkedSession, CreateSession, DeleteClosedSessions,
        DeleteClosedSessionsResult, ListSessions, ReadRunRecordEntries, ReadSessionEventRange,
        ReadSessionEvents, RetentionRootCursor, SessionCheckpoint, SessionLifecycleStatus,
        SessionListCursor, SessionListPage, SessionOrigin, SessionPage, SessionRecord,
        SessionStore, SessionStoreError, assignment_event, check_origin_limits, event_blob_roots,
        is_terminal_run_entry, largest_safe_fork_seq, lifecycle_at_fork, validate_fork_point,
    },
};
use profiles::NewSessionConfig;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::{
    PgStore,
    session_config::{PROFILE_COLUMNS, PROFILE_JOIN, copy_config, insert_config, listed_profile},
    shared::{
        event_seq_to_i64, i64_to_u64, session_position_from_i64, session_sql_error,
        session_store_error, u64_to_i64, usize_to_session_i64,
    },
};

const SESSION_COLUMNS: &str = r#"
    session_id,
    engine,
    revision,
    display_name,
    display_name_source,
    metadata_json,
    lifecycle_status,
    closed_at_seq,
    closed_at_ms,
    retention_root_session_id,
    delete_after_close_ms,
    delete_at_ms,
    lifecycle_controlled,
    head_seq,
    source_session_id,
    source_seq,
    origin_json,
    root_session_id,
    origin_parent_session_id,
    created_at_ms,
    updated_at_ms
"#;

const SESSION_SUMMARY: &str = "(SELECT to_jsonb(ss) FROM session_summary ss WHERE ss.universe_id = sessions.universe_id AND ss.session_id = sessions.session_id) AS summary_row";
const NO_SUMMARY: &str = "NULL::jsonb AS summary_row";

// Follow only inherited prefixes. A clone has no source_seq and a
// fork cannot see submissions made on its source after the fork.
const NATIVE_SUBMISSION_SQL: &str = r#"
    WITH RECURSIVE lineage AS (
        SELECT session_id, source_session_id, source_seq, head_seq AS through_seq
        FROM sessions WHERE universe_id = $1 AND session_id = $2
        UNION ALL
        SELECT s.session_id, s.source_session_id, s.source_seq,
               LEAST(l.through_seq, l.source_seq)
        FROM lineage l JOIN sessions s
          ON s.universe_id = $1 AND s.session_id = l.source_session_id
        WHERE l.source_seq IS NOT NULL
    )
    SELECT e.entry_json FROM lineage l JOIN session_events e
      ON e.universe_id = $1 AND e.session_id = l.session_id AND e.seq <= l.through_seq
    WHERE e.event_kind IN ('lightspeed.core.run.accepted', 'lightspeed.core.run.steering_accepted')
      AND COALESCE(e.entry_json #>> '{joins,submission_id}',
                   e.entry_json #>> '{event,payload,run,steering_accepted,submission_id}',
                   e.entry_json #>> '{event,payload,run,accepted,submission_id}') = $3
    LIMIT 1
"#;

impl PgStore {
    /// Find a committed keyed append in the recipient's own event log, even
    /// after compaction removed it from active model context.
    pub async fn first_applied_context_content(
        &self,
        session_id: &SessionId,
        key: &harness::ContextEntryKey,
        after_seq: u64,
    ) -> Result<Option<BlobRef>, SessionStoreError> {
        let content: Option<String> = sqlx::query_scalar(
            "SELECT CASE WHEN event_kind = $4 THEN native.content
                         ELSE entry_json #>> '{event,payload,entry,content,content_ref}' END
             FROM session_events
             LEFT JOIN LATERAL (
                 SELECT item #>> '{content,content_ref}' AS content
                 FROM jsonb_array_elements(
                     entry_json #> '{event,payload,context,entries_applied,entries}'
                 ) AS item WHERE item ->> 'key' = $5
             ) AS native ON true
             WHERE universe_id = $1 AND session_id = $2 AND seq > $3
               AND ((event_kind = $4 AND native.content IS NOT NULL)
                 OR (event_kind = $6 AND entry_json #>> '{event,payload,key}' = $5))
             ORDER BY seq LIMIT 1",
        )
        .bind(self.config.universe_id)
        .bind(session_id.as_str())
        .bind(u64_to_i64(after_seq, "context append receipt sequence")?)
        .bind(event_kind::CONTEXT_ENTRIES_APPLIED)
        .bind(key.as_str())
        .bind(harness::external::kind::AGENT_MESSAGE_ACCEPTED)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| session_sql_error("read context append receipt", error))?;
        content
            .map(|content| {
                BlobRef::parse(content).map_err(|error| SessionStoreError::Store {
                    message: format!(
                        "invalid content reference in context append receipt: {error}"
                    ),
                })
            })
            .transpose()
    }

    async fn append_inner(
        &self,
        request: AppendSessionEvents,
    ) -> Result<AppendSessionEventsResult, SessionStoreError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin append transaction", error))?;
        let (result, changes) = self.append_session_in_tx(&mut tx, request).await?;
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit append transaction", error))?;
        for change in changes {
            self.changes.publish(change);
        }
        Ok(result)
    }

    pub(super) async fn append_session_in_tx(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        request: AppendSessionEvents,
    ) -> Result<(AppendSessionEventsResult, Vec<crate::changes::Change>), SessionStoreError> {
        let needs_summary = request
            .events
            .iter()
            .any(|entry| harness::storage::summary::affects_projection(entry.event.kind.as_str()));
        let mut record = lock_session_catalog(
            tx,
            self.config.universe_id,
            &request.session_id,
            "lock session for append",
        )
        .await?;
        let actual_head = record.head.clone();
        if request.expected_head != actual_head {
            return Err(SessionStoreError::ExpectedHeadMismatch {
                session_id: request.session_id,
                expected: request.expected_head,
                actual: actual_head,
            });
        }

        if needs_summary {
            load_summary_in_tx(tx, self.config.universe_id, &mut record).await?;
        }
        let revision_before = record.revision;
        let bot_activity_before = (record.activity, record.lifecycle_status);
        let closed_before = record.closed_at_ms;
        let (record, committed) =
            append_events_in_tx(tx, self.config.universe_id, record, request.events).await?;

        let closed = closed_before != record.closed_at_ms;
        let descendants = if closed {
            bump_retention_descendants(tx, self.config.universe_id, &record).await?
        } else {
            Vec::new()
        };
        release_ended_assignments(
            tx,
            self.config.universe_id,
            &record.session_id,
            &committed,
            closed,
        )
        .await?;
        let bot_id = if bot_activity_before != (record.activity, record.lifecycle_status) {
            session_bot_in_tx(tx, self.config.universe_id, &record.session_id).await?
        } else {
            None
        };
        let mut changes = Vec::new();
        for (id, revision) in descendants {
            let mut change = crate::changes::Change::new(
                self.config.universe_id,
                crate::changes::ChangeKind::Session,
                id,
            );
            change.rev = u64::try_from(revision).ok();
            changes.push(change);
        }
        if let Some(last) = committed.last() {
            let mut change = crate::changes::Change::new(
                self.config.universe_id,
                crate::changes::ChangeKind::Session,
                request.session_id.as_str(),
            );
            change.seq = Some(last.position.seq.as_u64());
            change.rev = (record.revision != revision_before).then_some(record.revision);
            changes.push(change);
        }
        if let Some(bot_id) = bot_id {
            changes.push(crate::changes::Change::new(
                self.config.universe_id,
                crate::changes::ChangeKind::Bot,
                bot_id,
            ));
        }
        Ok((AppendSessionEventsResult { entries: committed }, changes))
    }

    /// The effective log through `through`, a head the caller already read. The
    /// log only grows, so this is a consistent snapshot at that head whatever
    /// lands after it.
    async fn read_effective_events_through(
        &self,
        session_id: &SessionId,
        through: u64,
    ) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
        let mut entries = Vec::new();
        let mut after = 0;
        while after < through {
            let page = self
                .read_effective_window_through(session_id, after, through, 512)
                .await?;
            if page.is_empty() {
                return Err(SessionStoreError::Store {
                    message: format!(
                        "session {session_id} effective log has a gap after seq {after}"
                    ),
                });
            }
            for entry in &page {
                let expected = after.saturating_add(1);
                if entry.position.seq.as_u64() != expected {
                    return Err(SessionStoreError::Store {
                        message: format!(
                            "session {session_id} effective log has a gap at seq {expected}"
                        ),
                    });
                }
                after = entry.position.seq.as_u64();
            }
            entries.extend(page);
        }
        Ok(entries)
    }

    async fn read_effective_window(
        &self,
        session_id: &SessionId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
        let record = self.load_session(session_id).await?.ok_or_else(|| {
            SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            }
        })?;
        let through = record.head.as_ref().map_or(0, |head| head.seq.as_u64());
        self.read_effective_window_through(session_id, after, through, limit)
            .await
    }

    async fn read_effective_window_through(
        &self,
        session_id: &SessionId,
        after: u64,
        through: u64,
        limit: usize,
    ) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let segments = self.resolve_segments(session_id, through).await?;
        let mut selected = Vec::with_capacity(limit);
        for segment in segments {
            if selected.len() >= limit {
                break;
            }
            let lower = segment.after.max(after);
            if segment.through <= lower {
                continue;
            }
            let remaining = limit.saturating_sub(selected.len());
            let mut entries = read_local_segment(
                &self.pool,
                self.config.universe_id,
                &segment.session_id,
                lower,
                segment.through,
                remaining,
            )
            .await?;
            selected.append(&mut entries);
        }
        Ok(selected)
    }

    async fn resolve_segments(
        &self,
        session_id: &SessionId,
        max_seq: u64,
    ) -> Result<Vec<SessionSegment>, SessionStoreError> {
        enum Task {
            Resolve {
                session_id: SessionId,
                max_seq: u64,
            },
            Local {
                session_id: SessionId,
                after: u64,
                through: u64,
            },
        }

        let mut tasks = vec![Task::Resolve {
            session_id: session_id.clone(),
            max_seq,
        }];
        let mut segments = Vec::new();
        let mut depth = 0usize;

        while let Some(task) = tasks.pop() {
            match task {
                Task::Local {
                    session_id,
                    after,
                    through,
                } => {
                    if through > after {
                        segments.push(SessionSegment {
                            session_id,
                            after,
                            through,
                        });
                    }
                }
                Task::Resolve {
                    session_id,
                    max_seq,
                } => {
                    depth = depth.saturating_add(1);
                    if depth > 256 {
                        return Err(SessionStoreError::Store {
                            message: format!(
                                "session lineage chain is too deep while resolving {session_id}"
                            ),
                        });
                    }
                    let record = self.load_session_required(&session_id).await?;
                    if let (Some(source_session_id), Some(source_seq)) =
                        (record.source_session_id.clone(), record.source_seq)
                    {
                        let branch_seq = source_seq.as_u64();
                        if max_seq <= branch_seq {
                            tasks.push(Task::Resolve {
                                session_id: source_session_id,
                                max_seq,
                            });
                        } else {
                            tasks.push(Task::Local {
                                session_id,
                                after: branch_seq,
                                through: max_seq,
                            });
                            tasks.push(Task::Resolve {
                                session_id: source_session_id,
                                max_seq: branch_seq,
                            });
                        }
                    } else {
                        tasks.push(Task::Local {
                            session_id,
                            after: 0,
                            through: max_seq,
                        });
                    }
                }
            }
        }

        Ok(segments)
    }

    async fn load_session_required(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.load_session(session_id)
            .await?
            .ok_or_else(|| SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            })
    }
}

#[derive(Clone, Debug)]
struct SessionSegment {
    session_id: SessionId,
    after: u64,
    through: u64,
}

impl PgStore {
    /// List projections for a bounded set of changed ids. Resolve inherited
    /// retention and control in this query, alongside the same access columns
    /// as session/list. Returned records are for display, not mutation.
    pub async fn session_summaries_by_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<crate::ListedSession>, SessionStoreError> {
        let columns = SESSION_COLUMNS
            .split(',')
            .map(str::trim)
            .filter(|column| !column.is_empty())
            .map(|column| match column {
                "delete_after_close_ms" | "delete_at_ms" | "lifecycle_controlled" => format!(
                    "CASE WHEN r.session_id IS NULL THEN s.{column} ELSE r.{column} END AS {column}"
                ),
                _ => format!("s.{column}"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let access = crate::access::session_summary_columns();
        let root = crate::access::SESSION_ROOT_JOIN;
        let query = format!("SELECT {columns}, to_jsonb(ss) AS summary_row, {access}, {PROFILE_COLUMNS}
            FROM sessions s
            LEFT JOIN session_summary ss ON ss.universe_id=s.universe_id AND ss.session_id=s.session_id
            {PROFILE_JOIN}
            {root}
            WHERE s.universe_id=$1 AND s.session_id=ANY($2) AND s.deleted_at_ms IS NULL");
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(ids)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| session_sql_error("load changed session summaries", e))?;
        rows.iter().map(listed_session_from_row).collect()
    }

    /// `list_sessions` narrowed by the audience of each session's root, with
    /// the access summary each view carries. With `profile`, only sessions that use it now, on
    /// whichever revision.
    pub async fn list_sessions_for(
        &self,
        request: ListSessions,
        filter: &crate::AccessFilter,
        profile: Option<&api::ProfileId>,
    ) -> Result<crate::SessionListPageWithAccess, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }
        let fetch_limit = usize_to_session_i64(request.limit.saturating_add(1), "limit")?;
        let (cursor_updated_at_ms, cursor_session_id) = match &request.cursor {
            Some(cursor) => (
                Some(u64_to_i64(cursor.updated_at_ms, "cursor updated_at_ms")?),
                Some(cursor.session_id.as_str().to_owned()),
            ),
            None => (None, None),
        };
        // Metadata predicates are appended only when their filter form is
        // present. Exact containment can use the GIN index; presence matching
        // uses PostgreSQL's native all-keys operator. A `$n IS NULL OR` form
        // would force weaker generic plans.
        let metadata_exact = request
            .metadata
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<BTreeMap<_, _>>();
        let metadata_keys = request
            .metadata
            .iter()
            .filter(|(_, value)| value.is_empty())
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        let metadata_filter = (!metadata_exact.is_empty())
            .then(|| metadata_json(&metadata_exact))
            .transpose()?;
        let metadata_predicate = match (metadata_filter.is_some(), metadata_keys.is_empty()) {
            (true, false) => "AND s.metadata_json @> $11 AND s.metadata_json ?& $12",
            (true, true) => "AND s.metadata_json @> $11",
            (false, false) => "AND s.metadata_json ?& $11",
            (false, true) => "",
        };
        let profile_predicate = profile.map_or_else(String::new, |_| {
            let metadata_binds =
                usize::from(metadata_filter.is_some()) + usize::from(!metadata_keys.is_empty());
            format!("AND st.profile_id = ${}", 11 + metadata_binds)
        });
        // Yes/no filters are appended only when present, like metadata.
        let closed_predicate = match request.closed {
            Some(true) => "AND s.lifecycle_status = 'closed'",
            Some(false) => "AND s.lifecycle_status <> 'closed'",
            None => "",
        };
        let subagent_predicate = match request.subagent {
            Some(true) => "AND s.origin_parent_session_id IS NOT NULL",
            Some(false) => "AND s.origin_parent_session_id IS NULL",
            None => "",
        };
        let (access_predicate, access_binds) = filter.session_clause(6);
        let summary_columns = crate::access::session_summary_columns();
        let root_join = crate::access::SESSION_ROOT_JOIN;
        // The root join brings columns of the same names; qualify ours.
        let session_columns = SESSION_COLUMNS
            .split(',')
            .map(str::trim)
            .filter(|column| !column.is_empty())
            .map(|column| format!("s.{column}"))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            r#"
            SELECT {session_columns}, to_jsonb(ss) AS summary_row, {summary_columns}, {PROFILE_COLUMNS}
            FROM sessions s
            LEFT JOIN session_summary ss ON ss.universe_id = s.universe_id AND ss.session_id = s.session_id
            {PROFILE_JOIN}
            {root_join}
            WHERE s.universe_id = $1 AND s.deleted_at_ms IS NULL
              AND ($2::bigint IS NULL OR (s.updated_at_ms, s.session_id) < ($2, $3))
              AND ($4::text IS NULL OR s.origin_parent_session_id = $4)
              {closed_predicate}
              {subagent_predicate}
              {access_predicate}
              AND ($9::boolean IS NULL OR COALESCE(r.lifecycle_controlled, s.lifecycle_controlled) = $9)
              AND (cardinality($10::text[]) = 0
                   OR s.root_session_id = ANY($10))
              {metadata_predicate}
              {profile_predicate}
            ORDER BY s.updated_at_ms DESC, s.session_id DESC
            LIMIT $5
            "#,
        );
        let sql = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(cursor_updated_at_ms)
            .bind(cursor_session_id)
            .bind(request.parent.as_ref().map(|id| id.as_str().to_owned()))
            .bind(fetch_limit);
        let mut sql = access_binds
            .bind(sql)
            .bind(request.lifecycle_controlled)
            .bind(
                request
                    .trees
                    .iter()
                    .map(|id| id.as_str().to_owned())
                    .collect::<Vec<_>>(),
            );
        if let Some(filter) = metadata_filter {
            sql = sql.bind(filter);
        }
        if !metadata_keys.is_empty() {
            sql = sql.bind(metadata_keys);
        }
        if let Some(profile) = profile {
            sql = sql.bind(profile.as_str().to_owned());
        }
        let rows = sql
            .fetch_all(&self.pool)
            .await
            .map_err(|error| session_sql_error("list sessions", error))?;

        let mut sessions = rows
            .iter()
            .map(listed_session_from_row)
            .collect::<Result<Vec<_>, SessionStoreError>>()?;
        let next_cursor = (sessions.len() > request.limit).then(|| {
            sessions.truncate(request.limit);
            let last = &sessions.last().expect("non-empty page").record;
            SessionListCursor {
                updated_at_ms: last.updated_at_ms,
                session_id: last.session_id.clone(),
            }
        });
        Ok(crate::SessionListPageWithAccess {
            sessions,
            next_cursor,
        })
    }
}

fn listed_session_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<crate::ListedSession, SessionStoreError> {
    Ok(crate::ListedSession {
        record: session_record_from_row(row)?,
        access: crate::access::summary_from_row(row).map_err(|error| SessionStoreError::Store {
            message: error.to_string(),
        })?,
        profile: listed_profile(row)?,
    })
}

#[derive(Clone, Copy)]
pub(crate) struct AssignmentClaim<'a> {
    pub(crate) execution_id: &'a str,
    pub(crate) submission_id: &'a harness::SubmissionId,
    pub(crate) existing: bool,
}

impl PgStore {
    pub(crate) async fn create_or_reserve_child(
        &self,
        request: CreateSession,
        engine: SessionEngine,
        config: Option<NewSessionConfig>,
        assignment: Option<AssignmentClaim<'_>>,
    ) -> Result<SessionRecord, SessionStoreError> {
        let denied = || SessionStoreError::SubagentAssignmentConflict {
            session_id: request.session_id.clone(),
        };
        if assignment.is_some() && request.origin.is_none() {
            return Err(denied());
        }
        if request.delete_after_close_ms == Some(0) {
            return Err(SessionStoreError::InvalidRetention {
                message: "deleteAfterCloseMs must be positive".to_owned(),
            });
        }
        self.require_active_universe()
            .await
            .map_err(|error| session_store_error("ensure universe", error))?;
        let created_at_ms = u64_to_i64(request.created_at_ms, "created_at_ms")?;
        let origin_parent = match request.origin.as_ref() {
            Some(origin) => Some(
                self.load_session(&origin.parent_session_id)
                    .await?
                    .ok_or_else(|| SessionStoreError::SessionNotFound {
                        session_id: origin.parent_session_id.clone(),
                    })?,
            ),
            None => None,
        };
        let retention_root_session_id = origin_parent.as_ref().map_or_else(
            || request.session_id.clone(),
            |parent| parent.retention_root_session_id.clone(),
        );
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin create session transaction", error))?;
        if let Some(origin) = &request.origin {
            if request.delete_after_close_ms.is_some() {
                return Err(SessionStoreError::SessionRetentionOwnedBy {
                    session_id: request.session_id,
                    retention_root_session_id: origin.root_session_id.clone(),
                });
            }
            // Match the lock order of cascade deletion. Both new children and
            // follow-up assignments reserve capacity under the same root lock.
            let mut locked = Vec::with_capacity(3);
            for id in [
                &retention_root_session_id,
                &origin.root_session_id,
                &origin.parent_session_id,
            ] {
                if locked.contains(&id) {
                    continue;
                }
                let record = lock_session_catalog(
                    &mut tx,
                    self.config.universe_id,
                    id,
                    "lock subagent lineage",
                )
                .await?;
                if (id == &origin.parent_session_id || id == &origin.root_session_id)
                    && record.lifecycle_status == SessionLifecycleStatus::Closed
                {
                    return Err(denied());
                }
                locked.push(id);
            }
            if let Some(claim) = assignment
                && let Some((child, renamed)) = self
                    .reserve_existing_assignment(&mut tx, claim, &request, engine, origin)
                    .await?
            {
                tx.commit()
                    .await
                    .map_err(|error| session_sql_error("commit assignment", error))?;
                if renamed {
                    self.publish_session(&child, None);
                }
                return Ok(child);
            }
        }
        let origin_columns = OriginColumns::from_origin(request.origin.as_ref())?;
        let query = format!(
            r#"
            INSERT INTO sessions (
                universe_id,
                session_id,
                display_name,
                origin_json,
                root_session_id,
                origin_parent_session_id,
                retention_root_session_id,
                delete_after_close_ms,
                created_at_ms,
                updated_at_ms,
                metadata_json, engine, display_name_source
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9, $10, $11, $12)
            ON CONFLICT (universe_id, session_id) DO NOTHING
            RETURNING {SESSION_COLUMNS}, {SESSION_SUMMARY}
            "#,
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(request.session_id.as_str())
            .bind(request.display_name.as_deref())
            .bind(origin_columns.json)
            .bind(
                request
                    .origin
                    .as_ref()
                    .map_or(&request.session_id, |origin| &origin.root_session_id)
                    .as_str(),
            )
            .bind(origin_columns.parent_session_id)
            .bind(retention_root_session_id.as_str())
            .bind(optional_u64_to_i64(
                request.delete_after_close_ms,
                "delete_after_close_ms",
            )?)
            .bind(created_at_ms)
            .bind(metadata_json(&request.metadata)?)
            .bind(engine.as_str())
            .bind(
                request
                    .display_name
                    .as_ref()
                    .and(request.display_name_source)
                    .map(DisplayNameSource::as_str),
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| session_sql_error("create session", error))?;

        let Some(row) = row else {
            return Err(SessionStoreError::SessionAlreadyExists {
                session_id: request.session_id,
            });
        };
        let record = session_record_from_row(&row)?;
        if let Some(config) = &config {
            insert_config(
                &mut tx,
                self.config.universe_id,
                &record.session_id,
                config,
                created_at_ms,
            )
            .await?;
        }
        if let Some(origin) = &record.origin {
            if let Some(claim) = assignment {
                self.claim_assignment(&mut tx, claim, origin, &record.session_id)
                    .await?;
            } else {
                check_origin_limits(origin, None)?;
            }
        }
        let bot_id = if record.origin.is_some() {
            session_bot_in_tx(&mut tx, self.config.universe_id, &record.session_id).await?
        } else {
            None
        };
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit create session", error))?;
        self.publish_session(&record, None);
        if let Some(bot_id) = bot_id {
            self.changed(crate::changes::ChangeKind::Bot, bot_id);
        }
        Ok(record)
    }

    /// A follow-up or retry reuses a row. A new invocation creates the child
    /// later in this transaction after confirming its ID is available.
    async fn reserve_existing_assignment(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        claim: AssignmentClaim<'_>,
        request: &CreateSession,
        engine: SessionEngine,
        origin: &SessionOrigin,
    ) -> Result<Option<(SessionRecord, bool)>, SessionStoreError> {
        let child_id = &request.session_id;
        let denied = || SessionStoreError::SubagentAssignmentConflict {
            session_id: child_id.clone(),
        };
        let replay = sqlx::query(
            "SELECT caller_session_id, target_session_id, submission_id, released AND run_id IS NULL AS given_up
             FROM session_assignments
             WHERE universe_id = $1 AND execution_id = $2",
        )
        .bind(self.config.universe_id)
        .bind(claim.execution_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|error| session_sql_error("read assignment claim", error))?;
        if replay.as_ref().is_some_and(|row| {
            // Accepted work cannot start twice, so its retry only finds the child again.
            row.get::<bool, _>("given_up")
                || row.get::<Option<String>, _>("submission_id").as_deref()
                    != Some(claim.submission_id.as_str())
                || row.get::<String, _>("caller_session_id") != origin.parent_session_id.as_str()
                || row.get::<Option<String>, _>("target_session_id").as_deref()
                    != Some(child_id.as_str())
        }) {
            return Err(denied());
        }
        if !claim.existing && replay.is_none() {
            return Ok(None);
        }
        let mut child =
            lock_session_catalog(tx, self.config.universe_id, child_id, "lock reusable child")
                .await?;
        if !child.accepts_subagent_assignment(origin, engine) {
            return Err(denied());
        }
        if replay.is_some() {
            return Ok(Some((child, false)));
        }
        self.claim_assignment(tx, claim, origin, child_id).await?;
        let renamed = if let Some(label) = &request.display_name {
            update_display_name(
                tx,
                self.config.universe_id,
                &mut child,
                Some(label.clone()),
                Some(DisplayNameSource::Agent),
            )
            .await?
        } else {
            false
        };
        Ok(Some((child, renamed)))
    }

    async fn claim_assignment(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        claim: AssignmentClaim<'_>,
        origin: &SessionOrigin,
        child_id: &SessionId,
    ) -> Result<(), SessionStoreError> {
        let busy =
            active_assignments_in_tx(tx, self.config.universe_id, &origin.root_session_id).await?;
        check_origin_limits(origin, Some(busy))?;
        let inserted = sqlx::query(
            "INSERT INTO session_assignments
                 (universe_id, execution_id, caller_session_id, target_session_id, submission_id, caller_root_session_id)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
        )
        .bind(self.config.universe_id)
        .bind(claim.execution_id)
        .bind(origin.parent_session_id.as_str())
        .bind(child_id.as_str())
        .bind(claim.submission_id.as_str())
        .bind(origin.root_session_id.as_str())
        .execute(&mut **tx)
        .await
        .map_err(|error| session_sql_error("claim subagent assignment", error))?;
        if inserted.rows_affected() == 0 {
            return Err(SessionStoreError::SubagentAssignmentConflict {
                session_id: child_id.clone(),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl SessionStore for PgStore {
    async fn create_session_with_engine(
        &self,
        request: CreateSession,
        engine: SessionEngine,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.create_or_reserve_child(request, engine, None, None)
            .await
    }

    async fn reserve_subagent_assignment(
        &self,
        execution_id: &str,
        submission_id: &harness::SubmissionId,
        child: CreateSession,
        engine: SessionEngine,
        existing: bool,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.create_or_reserve_child(
            child,
            engine,
            None,
            Some(AssignmentClaim {
                execution_id,
                submission_id,
                existing,
            }),
        )
        .await
    }

    async fn subagent_assignment_child(
        &self,
        execution_id: &str,
    ) -> Result<Option<SessionId>, SessionStoreError> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT target_session_id FROM session_assignments
             WHERE universe_id = $1 AND execution_id = $2 AND (NOT released OR run_id IS NOT NULL)
               AND target_session_id IS NOT NULL",
        )
        .bind(self.config.universe_id)
        .bind(execution_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| session_sql_error("lookup assignment", error))?;
        Ok(id.map(SessionId::new))
    }

    async fn child_has_active_assignment(
        &self,
        child_session_id: &SessionId,
    ) -> Result<bool, SessionStoreError> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM session_assignments
             WHERE universe_id = $1 AND target_session_id = $2 AND NOT released)",
        )
        .bind(self.config.universe_id)
        .bind(child_session_id.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|error| session_sql_error("check active child assignment", error))
    }

    async fn release_subagent_assignment(
        &self,
        execution_id: &str,
        parent_session_id: &SessionId,
    ) -> Result<Option<SessionId>, SessionStoreError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| session_sql_error("begin assignment release", e))?;
        // Wait for a claim in progress, which locks its caller before it writes the row. A
        // deleted caller still has a row until it is purged, and with it go its assignments.
        let root_session_id: Option<String> = sqlx::query_scalar(
            "SELECT root_session_id FROM sessions WHERE universe_id = $1 AND session_id = $2
             FOR KEY SHARE",
        )
        .bind(self.config.universe_id)
        .bind(parent_session_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| session_sql_error("lock assignment owner", error))?;
        let Some(root_session_id) = root_session_id else {
            return Ok(None);
        };
        let id: Option<Option<String>> = sqlx::query_scalar(
            "INSERT INTO session_assignments
                 (universe_id, execution_id, caller_session_id, caller_root_session_id, released)
             VALUES ($1, $2, $3, $4, true)
             ON CONFLICT (universe_id, execution_id) DO UPDATE SET released = true
             WHERE session_assignments.caller_session_id = EXCLUDED.caller_session_id
             RETURNING target_session_id",
        )
        .bind(self.config.universe_id)
        .bind(execution_id)
        .bind(parent_session_id.as_str())
        .bind(root_session_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| session_sql_error("release assignment", error))?;
        let id = id.ok_or_else(|| SessionStoreError::SubagentAssignmentConflict {
            session_id: parent_session_id.clone(),
        })?;
        tx.commit()
            .await
            .map_err(|e| session_sql_error("commit assignment release", e))?;
        Ok(id.map(SessionId::new))
    }

    async fn load_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionRecord>, SessionStoreError> {
        let query = format!(
            r#"
            SELECT {SESSION_COLUMNS}, {SESSION_SUMMARY}
            FROM sessions
            WHERE universe_id = $1 AND session_id = $2 AND deleted_at_ms IS NULL
            "#,
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(session_id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| session_sql_error("load session", error))?;

        row.as_ref().map(session_record_from_row).transpose()
    }

    async fn list_direct_child_ids(
        &self,
        parent: &SessionId,
        after: Option<&SessionId>,
        limit: usize,
    ) -> Result<Vec<SessionId>, SessionStoreError> {
        if limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit });
        }
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT session_id FROM sessions
             WHERE universe_id = $1 AND origin_parent_session_id = $2 AND deleted_at_ms IS NULL
               AND ($3::text IS NULL OR session_id > $3)
             ORDER BY session_id LIMIT $4",
        )
        .bind(self.config.universe_id)
        .bind(parent.as_str())
        .bind(after.map(SessionId::as_str))
        .bind(usize_to_session_i64(limit, "limit")?)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| session_sql_error("list owned child IDs", error))?;
        Ok(ids.into_iter().map(SessionId::new).collect())
    }

    async fn list_open_children(
        &self,
        parent: &SessionId,
        after: Option<&SessionId>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, SessionStoreError> {
        if limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit });
        }
        let query = format!(
            r#"
            SELECT {SESSION_COLUMNS}, {SESSION_SUMMARY} FROM sessions
            WHERE universe_id = $1 AND origin_parent_session_id = $2
              AND deleted_at_ms IS NULL AND lifecycle_status = 'open'
              AND ($3::text IS NULL OR session_id COLLATE "C" > $3)
            ORDER BY session_id COLLATE "C" LIMIT $4"#
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(parent.as_str())
            .bind(after.map(SessionId::as_str))
            .bind(usize_to_session_i64(limit, "limit")?)
            .fetch_all(&self.pool)
            .await
            .map_err(|error| session_sql_error("list open children", error))?;
        rows.iter().map(session_record_from_row).collect()
    }

    async fn list_sessions(
        &self,
        request: ListSessions,
    ) -> Result<SessionListPage, SessionStoreError> {
        let page = self
            .list_sessions_for(request, &crate::AccessFilter::default(), None)
            .await?;
        Ok(SessionListPage {
            sessions: page
                .sessions
                .into_iter()
                .map(|listed| listed.record)
                .collect(),
            next_cursor: page.next_cursor,
        })
    }

    async fn set_session_display_name(
        &self,
        session_id: &SessionId,
        display_name: Option<String>,
        display_name_source: Option<DisplayNameSource>,
    ) -> Result<SessionRecord, SessionStoreError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin session name transaction", error))?;
        let mut record = lock_session(
            &mut tx,
            self.config.universe_id,
            session_id,
            "lock session for name",
        )
        .await?;
        if !update_display_name(
            &mut tx,
            self.config.universe_id,
            &mut record,
            display_name,
            display_name_source,
        )
        .await?
        {
            return Ok(record);
        }
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit session name", error))?;
        self.publish_session(&record, None);
        Ok(record)
    }

    async fn set_session_metadata(
        &self,
        session_id: &SessionId,
        metadata: BTreeMap<String, String>,
    ) -> Result<SessionRecord, SessionStoreError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin session metadata transaction", error))?;
        let mut record = lock_session(
            &mut tx,
            self.config.universe_id,
            session_id,
            "lock session for metadata",
        )
        .await?;
        if record.metadata == metadata {
            return Ok(record);
        }
        sqlx::query("UPDATE sessions SET metadata_json=$3, revision=revision+1 WHERE universe_id=$1 AND session_id=$2")
            .bind(self.config.universe_id).bind(session_id.as_str()).bind(metadata_json(&metadata)?)
            .execute(&mut *tx).await.map_err(|error| session_sql_error("set session metadata", error))?;
        record.metadata = metadata;
        record.revision += 1;
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit session metadata", error))?;
        self.publish_session(&record, None);
        Ok(record)
    }

    async fn set_session_retention(
        &self,
        session_id: &SessionId,
        delete_after_close_ms: Option<u64>,
    ) -> Result<SessionRecord, SessionStoreError> {
        if delete_after_close_ms == Some(0) {
            return Err(SessionStoreError::InvalidRetention {
                message: "deleteAfterCloseMs must be positive".to_owned(),
            });
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin retention transaction", error))?;
        let record = lock_session(
            &mut tx,
            self.config.universe_id,
            session_id,
            "lock session for retention",
        )
        .await?;
        if record.retention_root_session_id != *session_id {
            return Err(SessionStoreError::SessionRetentionOwnedBy {
                session_id: session_id.clone(),
                retention_root_session_id: record.retention_root_session_id,
            });
        }
        if record.delete_after_close_ms == delete_after_close_ms {
            return Ok(record);
        }
        let query = format!(
            r#"
            UPDATE sessions
            SET delete_after_close_ms = $3, revision=revision+1
            WHERE universe_id = $1 AND session_id = $2 AND deleted_at_ms IS NULL
            RETURNING {SESSION_COLUMNS}, {SESSION_SUMMARY}
            "#,
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(session_id.as_str())
            .bind(optional_u64_to_i64(
                delete_after_close_ms,
                "delete_after_close_ms",
            )?)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| session_sql_error("set session retention", error))?;
        let record = session_record_from_row(&row)?;
        let descendants =
            bump_retention_descendants(&mut tx, self.config.universe_id, &record).await?;
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit retention transaction", error))?;
        self.publish_session(&record, None);
        self.publish_session_revisions(descendants);
        Ok(record)
    }

    async fn list_retention_roots_due_for_deletion(
        &self,
        now_ms: u64,
        after: Option<&RetentionRootCursor>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, SessionStoreError> {
        if limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit });
        }
        let query = format!(
            r#"
            SELECT {SESSION_COLUMNS}, {SESSION_SUMMARY}
            FROM sessions
            WHERE universe_id = $1 AND deleted_at_ms IS NULL
              AND retention_root_session_id = session_id
              AND lifecycle_status = 'closed'
              AND delete_at_ms IS NOT NULL
              AND delete_at_ms <= $2
              AND (delete_at_ms, session_id) > ($4, $5)
            ORDER BY delete_at_ms, session_id
            LIMIT $3
            "#,
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(u64_to_i64(now_ms, "retention now_ms")?)
            .bind(usize_to_session_i64(limit, "retention limit")?)
            .bind(
                after
                    .map(|after| u64_to_i64(after.delete_at_ms, "retention cursor"))
                    .transpose()?
                    .unwrap_or(-1),
            )
            .bind(after.map_or("", |after| after.session_id.as_str()))
            .fetch_all(&self.pool)
            .await
            .map_err(|error| session_sql_error("list due retention roots", error))?;
        rows.iter().map(session_record_from_row).collect()
    }

    async fn discard_unopened_session(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, SessionStoreError> {
        let Some(snapshot) = self.load_session(session_id).await? else {
            return Ok(false);
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin discard session", error))?;
        // Serialize with child creation using the same root-first lock order as deletion.
        let root = match lock_session_catalog(
            &mut tx,
            self.config.universe_id,
            &snapshot.retention_root_session_id,
            "lock discard root",
        )
        .await
        {
            Ok(root) => root,
            Err(SessionStoreError::SessionNotFound { .. }) => return Ok(false),
            Err(error) => return Err(error),
        };
        let record = if root.session_id == *session_id {
            root
        } else {
            match lock_session_catalog(
                &mut tx,
                self.config.universe_id,
                session_id,
                "lock discarded session",
            )
            .await
            {
                Ok(record) => record,
                Err(SessionStoreError::SessionNotFound { .. }) => return Ok(false),
                Err(error) => return Err(error),
            }
        };
        if record.lifecycle_status != SessionLifecycleStatus::New || record.head.is_some() {
            return Ok(false);
        }
        let has_children: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE universe_id=$1
             AND (origin_parent_session_id=$2 OR (source_session_id=$2 AND source_seq IS NOT NULL)))"
        ).bind(self.config.universe_id).bind(session_id.as_str()).fetch_one(&mut *tx).await
            .map_err(|error| session_sql_error("check discarded session children", error))?;
        if has_children {
            return Ok(false);
        }
        let bot_id = session_bot_in_tx(&mut tx, self.config.universe_id, session_id).await?;
        // Preserve the fence for a late prepare if its unopened child is discarded.
        sqlx::query(
            "UPDATE session_assignments SET target_session_id = NULL, released = true
             WHERE universe_id = $1 AND target_session_id = $2",
        )
        .bind(self.config.universe_id)
        .bind(session_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|error| session_sql_error("fence discarded assignments", error))?;
        sqlx::query("DELETE FROM sessions WHERE universe_id=$1 AND session_id=$2")
            .bind(self.config.universe_id)
            .bind(session_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|error| session_sql_error("discard unopened session", error))?;
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit discarded session", error))?;
        let mut discarded = record;
        discarded.revision += 1;
        self.publish_session(&discarded, None);
        if let Some(bot_id) = bot_id {
            self.changed(crate::changes::ChangeKind::Bot, bot_id);
        }
        Ok(true)
    }

    async fn delete_closed_sessions(
        &self,
        request: DeleteClosedSessions,
    ) -> Result<DeleteClosedSessionsResult, SessionStoreError> {
        self.delete_closed_sessions_with_options(request, false, false)
            .await
    }

    async fn create_cloned_session(
        &self,
        request: CreateClonedSession,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.require_active_universe()
            .await
            .map_err(|error| session_store_error("ensure universe", error))?;
        let created_at_ms = u64_to_i64(request.created_at_ms, "created_at_ms")?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin clone transaction", error))?;

        let source = lock_session_catalog(
            &mut tx,
            self.config.universe_id,
            &request.source_session_id,
            "clone source",
        )
        .await?;
        source.ensure_branchable()?;
        let query = format!(
            r#"
            INSERT INTO sessions (
                universe_id,
                session_id,
                source_session_id,
                source_seq,
                retention_root_session_id,
                root_session_id,
                created_at_ms,
                updated_at_ms
            )
            VALUES ($1, $2, $3, NULL, $2, $2, $4, $4)
            ON CONFLICT (universe_id, session_id) DO NOTHING
            RETURNING {SESSION_COLUMNS}, {SESSION_SUMMARY}
            "#,
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(request.session_id.as_str())
            .bind(request.source_session_id.as_str())
            .bind(created_at_ms)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| session_sql_error("create cloned session", error))?;

        let Some(row) = row else {
            return Err(SessionStoreError::SessionAlreadyExists {
                session_id: request.session_id,
            });
        };
        let record = session_record_from_row(&row)?;
        copy_config(
            &mut tx,
            self.config.universe_id,
            &request.source_session_id,
            &request.session_id,
        )
        .await?;
        let (record, _) = append_events_in_tx(
            &mut tx,
            self.config.universe_id,
            record,
            request.opening_events,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit clone transaction", error))?;
        self.publish_session(&record, record.head.as_ref().map(|head| head.seq.as_u64()));
        Ok(record)
    }

    async fn create_forked_session(
        &self,
        request: CreateForkedSession,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.require_active_universe()
            .await
            .map_err(|error| session_store_error("ensure universe", error))?;
        let source_record = self
            .load_session(&request.source_session_id)
            .await?
            .ok_or_else(|| SessionStoreError::SessionNotFound {
                session_id: request.source_session_id.clone(),
            })?;
        source_record.ensure_branchable()?;
        // Most of the log is read before taking any lock, so a long session's
        // appends do not wait on it. The fork point is judged further down,
        // under the locks.
        let read_head = source_record
            .head
            .as_ref()
            .map_or(0, |head| head.seq.as_u64());
        let mut source_entries = self
            .read_effective_events_through(&request.source_session_id, read_head)
            .await?;

        let created_at_ms = u64_to_i64(request.created_at_ms, "created_at_ms")?;
        let source_seq_u64 = request.source_seq.as_u64();
        let head_seq = if source_seq_u64 == 0 {
            None
        } else {
            Some(u64_to_i64(source_seq_u64, "fork head_seq")?)
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin fork transaction", error))?;
        let retention_root = lock_session_catalog(
            &mut tx,
            self.config.universe_id,
            &source_record.retention_root_session_id,
            "lock retention root for fork creation",
        )
        .await?;
        let source = if source_record.session_id == retention_root.session_id {
            retention_root
        } else {
            lock_session_catalog(
                &mut tx,
                self.config.universe_id,
                &request.source_session_id,
                "fork source",
            )
            .await?
        };
        source.ensure_branchable()?;
        // Appends hold this row's lock, so the head is final until the fork
        // commits. A run appended since the read above sits in the session's
        // own log, past any inherited prefix, and is seen by this validation.
        let source_head = source.head.as_ref().map_or(0, |head| head.seq.as_u64());
        source_entries.extend(
            read_local_segment(
                &mut *tx,
                self.config.universe_id,
                &request.source_session_id,
                read_head,
                source_head,
                source_head.saturating_sub(read_head) as usize,
            )
            .await?,
        );
        validate_fork_point(
            &request.source_session_id,
            request.source_seq,
            &source_entries,
            source_head,
        )?;
        let (lifecycle_status, closed_at_seq) = lifecycle_at_fork(&source, request.source_seq);
        let closed_at_ms = closed_at_seq.and(source.closed_at_ms);
        let query = format!(
            r#"
            INSERT INTO sessions (
                universe_id,
                session_id,
                lifecycle_status,
                closed_at_seq,
                closed_at_ms,
                retention_root_session_id,
                lifecycle_controlled,
                head_seq,
                source_session_id,
                source_seq,
                created_at_ms,
                updated_at_ms,
                root_session_id
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11, $2)
            ON CONFLICT (universe_id, session_id) DO NOTHING
            RETURNING {SESSION_COLUMNS}, {SESSION_SUMMARY}
            "#,
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(request.session_id.as_str())
            .bind(session_lifecycle_status_str(lifecycle_status))
            .bind(optional_event_seq_to_i64(closed_at_seq, "closed_at_seq")?)
            .bind(optional_u64_to_i64(closed_at_ms, "closed_at_ms")?)
            .bind(source.retention_root_session_id.as_str())
            .bind(false)
            .bind(head_seq)
            .bind(request.source_session_id.as_str())
            .bind(u64_to_i64(source_seq_u64, "source_seq")?)
            .bind(created_at_ms)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| session_sql_error("create forked session", error))?;

        let Some(row) = row else {
            return Err(SessionStoreError::SessionAlreadyExists {
                session_id: request.session_id,
            });
        };
        let mut record = session_record_from_row(&row)?;
        copy_config(
            &mut tx,
            self.config.universe_id,
            &request.source_session_id,
            &request.session_id,
        )
        .await?;
        for entry in source_entries
            .iter()
            .filter(|entry| entry.position.seq <= request.source_seq)
        {
            project_summary_in_tx(&mut tx, self.config.universe_id, &mut record, entry).await?;
        }
        write_summary(&mut tx, self.config.universe_id, &record).await?;
        write_session_projection(&mut tx, self.config.universe_id, &record).await?;
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit fork transaction", error))?;
        self.publish_session(&record, record.head.as_ref().map(|head| head.seq.as_u64()));
        Ok(record)
    }

    async fn safe_fork_seq(&self, session_id: &SessionId) -> Result<EventSeq, SessionStoreError> {
        let record = self.load_session_required(session_id).await?;
        record.ensure_core_fork_history()?;
        let head = record.head.map_or(0, |head| head.seq.as_u64());
        let entries = self.read_effective_events_through(session_id, head).await?;
        Ok(largest_safe_fork_seq(&entries, head))
    }

    async fn record_execution_failure(
        &self,
        session_id: &SessionId,
        expected_revision: Option<u64>,
        failure: Option<harness::storage::summary::ExecutionFailure>,
        at_ms: u64,
    ) -> Result<bool, SessionStoreError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin execution observation", error))?;
        let mut record = lock_session(
            &mut tx,
            self.config.universe_id,
            session_id,
            "lock execution observation",
        )
        .await?;
        if record.lifecycle_status == SessionLifecycleStatus::Closed
            || expected_revision.is_some_and(|rev| rev != record.revision)
        {
            return Ok(false);
        }
        if failure.is_some() && failure == record.summary.execution_failure {
            return Ok(false);
        }
        record.summary.execution_failure = failure;
        record.summary.execution_failure_at_ms = failure.map(|_| at_ms);
        record.revision += 1;
        write_summary(&mut tx, self.config.universe_id, &record).await?;
        sqlx::query("UPDATE sessions SET revision=$3 WHERE universe_id=$1 AND session_id=$2")
            .bind(self.config.universe_id)
            .bind(session_id.as_str())
            .bind(u64_to_i64(record.revision, "revision")?)
            .execute(&mut *tx)
            .await
            .map_err(|error| session_sql_error("update execution observation", error))?;
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit execution observation", error))?;
        self.publish_session(&record, None);
        Ok(true)
    }

    async fn append(
        &self,
        request: AppendSessionEvents,
    ) -> Result<AppendSessionEventsResult, SessionStoreError> {
        self.append_inner(request).await
    }

    async fn read_after(
        &self,
        request: ReadSessionEvents,
    ) -> Result<SessionPage, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }

        let after = request.after.map_or(0, |seq| seq.as_u64());
        let mut selected = self
            .read_effective_window(&request.session_id, after, request.limit.saturating_add(1))
            .await?;

        let complete = selected.len() <= request.limit;
        if !complete {
            selected.truncate(request.limit);
        }
        let next_after = selected.last().map(|entry| entry.position.seq);
        Ok(SessionPage {
            entries: selected,
            next_after,
            complete,
        })
    }

    async fn read_run_record_entries(
        &self,
        request: ReadRunRecordEntries,
    ) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }
        let record = self.load_session_required(&request.session_id).await?;
        let through = record.head.as_ref().map_or(0, |head| head.seq.as_u64());
        let run_ids = request.run_ids();
        let kinds = match record.engine {
            SessionEngine::Core => event_kind::RUN_RECORD_KINDS.as_slice(),
            SessionEngine::External => harness::external::kind::RUN_RECORD_KINDS,
        };
        // A generic prepared plan cannot prove ANY($5) implies the partial
        // run-record index predicate. Only interpolate static codec constants.
        let query = format!(
            r#"
            SELECT entry_json
            FROM session_events
            WHERE universe_id = $1
              AND session_id = $2
              AND seq > $3
              AND seq <= $4
              AND event_kind IN ('{}')
              AND (entry_json #>> '{{joins,run_id}}')::bigint >= $5
              AND (entry_json #>> '{{joins,run_id}}')::bigint < $6
            ORDER BY seq
            "#,
            kinds.join("','"),
        );
        let mut entries = Vec::new();
        for segment in self.resolve_segments(&request.session_id, through).await? {
            let rows = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
                .bind(self.config.universe_id)
                .bind(segment.session_id.as_str())
                .bind(u64_to_i64(segment.after, "run record read seq")?)
                .bind(u64_to_i64(segment.through, "run record read seq")?)
                .bind(u64_to_i64(run_ids.start, "run record read run id")?)
                .bind(u64_to_i64(run_ids.end, "run record read run id")?)
                .fetch_all(&self.pool)
                .await
                .map_err(|error| session_sql_error("read run record entries", error))?;
            for row in &rows {
                entries.push(session_entry_from_row(row)?);
            }
        }
        Ok(entries)
    }

    async fn read_external_agent_messages(
        &self,
        request: ReadSessionEventRange,
    ) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }
        let rows = sqlx::query(
            "SELECT entry_json FROM session_events WHERE universe_id=$1 AND session_id=$2
             AND seq > $3 AND seq <= $4 AND event_kind=$5 ORDER BY seq LIMIT $6",
        )
        .bind(self.config.universe_id)
        .bind(request.session_id.as_str())
        .bind(u64_to_i64(request.after.as_u64(), "external note cursor")?)
        .bind(u64_to_i64(request.through.as_u64(), "external note fence")?)
        .bind(harness::external::kind::AGENT_MESSAGE_ACCEPTED)
        .bind(
            i64::try_from(request.limit).map_err(|_| SessionStoreError::InvalidLimit {
                limit: request.limit,
            })?,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|error| session_sql_error("read external agent messages", error))?;
        rows.iter().map(session_entry_from_row).collect()
    }

    async fn native_submission_event(
        &self,
        session_id: &SessionId,
        submission_id: &harness::SubmissionId,
    ) -> Result<Option<harness::CoreAgentEntry>, SessionStoreError> {
        let row = sqlx::query(NATIVE_SUBMISSION_SQL)
            .bind(self.config.universe_id)
            .bind(session_id.as_str())
            .bind(submission_id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| session_sql_error("read native submission receipt", error))?;
        row.as_ref()
            .map(|row| {
                harness::CoreAgentCodec
                    .decode_entry(&session_entry_from_row(row)?)
                    .map_err(|error| SessionStoreError::Store {
                        message: format!("decode native submission receipt: {error}"),
                    })
            })
            .transpose()
    }

    async fn external_submission_event(
        &self,
        session_id: &SessionId,
        submission_id: &harness::SubmissionId,
    ) -> Result<Option<StoredSessionEntry>, SessionStoreError> {
        self.load_session_required(session_id).await?;
        let row = sqlx::query(
            "SELECT entry_json FROM session_events WHERE universe_id=$1 AND session_id=$2
             AND event_kind IN ('lightspeed.external.run.accepted',
                 'lightspeed.external.run.steering_accepted', 'lightspeed.external.command.dispatched')
             AND entry_json #>> '{event,payload,submission_id}' = $3 ORDER BY seq DESC LIMIT 1",
        )
            .bind(self.config.universe_id)
            .bind(session_id.as_str())
            .bind(submission_id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| session_sql_error("find external submission", error))?;
        row.as_ref().map(session_entry_from_row).transpose()
    }

    async fn read_range(
        &self,
        request: ReadSessionEventRange,
    ) -> Result<SessionPage, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }
        self.load_session_required(&request.session_id).await?;
        if request.after >= request.through {
            return Ok(SessionPage {
                entries: Vec::new(),
                next_after: Some(request.after),
                complete: true,
            });
        }
        let mut selected = self
            .read_effective_window_through(
                &request.session_id,
                request.after.as_u64(),
                request.through.as_u64(),
                request.limit.saturating_add(1),
            )
            .await?;
        let complete = selected.len() <= request.limit;
        if !complete {
            selected.truncate(request.limit);
        }
        let next_after = selected.last().map(|entry| entry.position.seq);
        Ok(SessionPage {
            entries: selected,
            next_after,
            complete,
        })
    }

    async fn load_checkpoint(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionCheckpoint>, SessionStoreError> {
        let row = sqlx::query(
            r#"
            SELECT through_seq, format_version, state_digest,
                   lineage_source_session_id, lineage_source_seq,
                   byte_len, created_at_ms
            FROM session_checkpoints
            WHERE universe_id = $1 AND session_id = $2
              AND EXISTS (SELECT 1 FROM sessions s WHERE s.universe_id = $1 AND s.session_id = $2 AND s.deleted_at_ms IS NULL)
            "#,
        )
        .bind(self.config.universe_id)
        .bind(session_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| session_sql_error("load session checkpoint", error))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let state_digest: String = row
            .try_get("state_digest")
            .map_err(|error| session_sql_error("decode checkpoint digest", error))?;
        let state_ref =
            harness::BlobRef::parse(format!("sha256:{state_digest}")).map_err(|error| {
                SessionStoreError::Store {
                    message: format!("decode checkpoint blob ref: {error}"),
                }
            })?;
        let through_seq: i64 = row
            .try_get("through_seq")
            .map_err(|error| session_sql_error("decode checkpoint sequence", error))?;
        let format_version: i32 = row
            .try_get("format_version")
            .map_err(|error| session_sql_error("decode checkpoint format", error))?;
        let lineage_source_session_id = row
            .try_get::<Option<String>, _>("lineage_source_session_id")
            .map_err(|error| session_sql_error("decode checkpoint lineage session", error))?
            .map(SessionId::try_new)
            .transpose()
            .map_err(|error| SessionStoreError::Store {
                message: format!("decode checkpoint lineage session: {error}"),
            })?;
        let lineage_source_seq = row
            .try_get::<Option<i64>, _>("lineage_source_seq")
            .map_err(|error| session_sql_error("decode checkpoint lineage sequence", error))?
            .map(|seq| i64_to_u64(seq, "checkpoint lineage sequence").map(EventSeq::new))
            .transpose()
            .map_err(|message| SessionStoreError::Store { message })?;
        let byte_len: i64 = row
            .try_get("byte_len")
            .map_err(|error| session_sql_error("decode checkpoint byte length", error))?;
        let created_at_ms: i64 = row
            .try_get("created_at_ms")
            .map_err(|error| session_sql_error("decode checkpoint created time", error))?;
        Ok(Some(SessionCheckpoint {
            session_id: session_id.clone(),
            through_seq: EventSeq::new(
                i64_to_u64(through_seq, "checkpoint sequence")
                    .map_err(|message| SessionStoreError::Store { message })?,
            ),
            format_version: u32::try_from(format_version).map_err(|_| {
                SessionStoreError::Store {
                    message: format!("checkpoint format version is invalid: {format_version}"),
                }
            })?,
            state_ref,
            lineage_source_session_id,
            lineage_source_seq,
            byte_len: i64_to_u64(byte_len, "checkpoint byte length")
                .map_err(|message| SessionStoreError::Store { message })?,
            created_at_ms: i64_to_u64(created_at_ms, "checkpoint created time")
                .map_err(|message| SessionStoreError::Store { message })?,
        }))
    }

    async fn advance_checkpoint(
        &self,
        request: AdvanceSessionCheckpoint,
    ) -> Result<bool, SessionStoreError> {
        let checkpoint = request.checkpoint;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| session_sql_error("begin checkpoint transaction", e))?;
        lock_session_catalog(
            &mut tx,
            self.config.universe_id,
            &checkpoint.session_id,
            "lock checkpoint session",
        )
        .await?;
        let digest = checkpoint
            .state_ref
            .as_str()
            .strip_prefix("sha256:")
            .ok_or_else(|| SessionStoreError::Store {
                message: format!("unsupported checkpoint blob ref: {}", checkpoint.state_ref),
            })?;
        let result = sqlx::query(
            r#"
            INSERT INTO session_checkpoints (
                universe_id, session_id, through_seq, format_version,
                state_digest, lineage_source_session_id, lineage_source_seq,
                byte_len, created_at_ms
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            ON CONFLICT (universe_id, session_id) DO UPDATE SET
                through_seq = excluded.through_seq,
                format_version = excluded.format_version,
                state_digest = excluded.state_digest,
                lineage_source_session_id = excluded.lineage_source_session_id,
                lineage_source_seq = excluded.lineage_source_seq,
                byte_len = excluded.byte_len,
                created_at_ms = excluded.created_at_ms
            WHERE session_checkpoints.through_seq < excluded.through_seq
               OR (session_checkpoints.through_seq = excluded.through_seq
                   AND session_checkpoints.format_version <> excluded.format_version)
            "#,
        )
        .bind(self.config.universe_id)
        .bind(checkpoint.session_id.as_str())
        .bind(event_seq_to_i64(checkpoint.through_seq)?)
        .bind(
            i32::try_from(checkpoint.format_version).map_err(|_| SessionStoreError::Store {
                message: "checkpoint format version exceeds Postgres integer".to_owned(),
            })?,
        )
        .bind(digest)
        .bind(
            checkpoint
                .lineage_source_session_id
                .as_ref()
                .map(SessionId::as_str),
        )
        .bind(
            checkpoint
                .lineage_source_seq
                .map(event_seq_to_i64)
                .transpose()?,
        )
        .bind(u64_to_i64(checkpoint.byte_len, "checkpoint byte length")?)
        .bind(u64_to_i64(
            checkpoint.created_at_ms,
            "checkpoint created time",
        )?)
        .execute(&mut *tx)
        .await
        .map_err(|error| session_sql_error("advance session checkpoint", error))?;
        tx.commit()
            .await
            .map_err(|e| session_sql_error("commit checkpoint transaction", e))?;
        Ok(result.rows_affected() == 1)
    }

    async fn head(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionPosition>, SessionStoreError> {
        let head = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT head_seq FROM sessions WHERE universe_id=$1 AND session_id=$2 AND deleted_at_ms IS NULL"
        ).bind(self.config.universe_id).bind(session_id.as_str()).fetch_optional(&self.pool).await
            .map_err(|error| session_sql_error("read session head", error))?;
        session_position_from_i64(head.flatten())
    }
}

async fn read_local_segment<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    universe_id: Uuid,
    session_id: &SessionId,
    after: u64,
    through: u64,
    limit: usize,
) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
    let rows = sqlx::query(
        r#"
        SELECT entry_json
        FROM session_events
        WHERE universe_id = $1
          AND session_id = $2
          AND seq > $3
          AND seq <= $4
        ORDER BY seq
        LIMIT $5
        "#,
    )
    .bind(universe_id)
    .bind(session_id.as_str())
    .bind(u64_to_i64(after, "read_after seq")?)
    .bind(u64_to_i64(through, "read through seq")?)
    .bind(usize_to_session_i64(limit, "read_after limit")?)
    .fetch_all(executor)
    .await
    .map_err(|error| session_sql_error("read session event segment", error))?;

    rows.iter().map(session_entry_from_row).collect()
}

fn session_record_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<SessionRecord, SessionStoreError> {
    let session_id = row
        .try_get::<String, _>("session_id")
        .map_err(|error| session_sql_error("decode session id", error))
        .and_then(|value| {
            SessionId::parse(value).map_err(|error| SessionStoreError::Store {
                message: format!("decode session id: {error}"),
            })
        })?;
    let display_name = row
        .try_get::<Option<String>, _>("display_name")
        .map_err(|error| session_sql_error("decode session display name", error))?;
    let display_name_source = match row
        .try_get::<Option<&str>, _>("display_name_source")
        .map_err(|error| session_sql_error("decode session display name source", error))?
    {
        None => None,
        Some("user") => Some(DisplayNameSource::User),
        Some("agent") => Some(DisplayNameSource::Agent),
        Some("system") => Some(DisplayNameSource::System),
        Some(value) => {
            return Err(SessionStoreError::Store {
                message: format!("invalid session display name source: {value}"),
            });
        }
    };
    let metadata = row
        .try_get::<serde_json::Value, _>("metadata_json")
        .map_err(|error| session_sql_error("decode session metadata", error))
        .and_then(|value| {
            serde_json::from_value::<BTreeMap<String, String>>(value).map_err(|error| {
                SessionStoreError::Store {
                    message: format!("decode session metadata: {error}"),
                }
            })
        })?;
    let lifecycle_status = row
        .try_get::<String, _>("lifecycle_status")
        .map_err(|error| session_sql_error("decode session lifecycle status", error))
        .and_then(|value| session_lifecycle_status_from_str(&value))?;
    let closed_at_seq = row
        .try_get::<Option<i64>, _>("closed_at_seq")
        .map_err(|error| session_sql_error("decode closed_at_seq", error))
        .and_then(optional_event_seq_from_i64)?;
    let closed_at_ms = row
        .try_get::<Option<i64>, _>("closed_at_ms")
        .map_err(|error| session_sql_error("decode closed_at_ms", error))
        .and_then(|value| optional_i64_to_u64(value, "closed_at_ms"))?;
    let retention_root_session_id = row
        .try_get::<String, _>("retention_root_session_id")
        .map_err(|error| session_sql_error("decode retention root session id", error))
        .and_then(|value| {
            SessionId::parse(value).map_err(|error| SessionStoreError::Store {
                message: format!("decode retention root session id: {error}"),
            })
        })?;
    let delete_after_close_ms = row
        .try_get::<Option<i64>, _>("delete_after_close_ms")
        .map_err(|error| session_sql_error("decode delete_after_close_ms", error))
        .and_then(|value| optional_i64_to_u64(value, "delete_after_close_ms"))?;
    let delete_at_ms = row
        .try_get::<Option<i64>, _>("delete_at_ms")
        .map_err(|error| session_sql_error("decode delete_at_ms", error))
        .and_then(|value| optional_i64_to_u64(value, "delete_at_ms"))?;
    let lifecycle_controlled = row
        .try_get::<bool, _>("lifecycle_controlled")
        .map_err(|error| session_sql_error("decode lifecycle_controlled", error))?;
    let (activity, summary) = decode_summary(
        row.try_get("summary_row")
            .map_err(|error| session_sql_error("decode session summary", error))?,
    )?;
    let head_seq = row
        .try_get::<Option<i64>, _>("head_seq")
        .map_err(|error| session_sql_error("decode session head", error))?;
    let source_session_id = row
        .try_get::<Option<String>, _>("source_session_id")
        .map_err(|error| session_sql_error("decode source session id", error))?
        .map(SessionId::parse)
        .transpose()
        .map_err(|error| SessionStoreError::Store {
            message: format!("decode source session id: {error}"),
        })?;
    let source_seq = row
        .try_get::<Option<i64>, _>("source_seq")
        .map_err(|error| session_sql_error("decode source seq", error))
        .and_then(optional_event_seq_from_i64)?;
    let created_at_ms = row
        .try_get::<i64, _>("created_at_ms")
        .map_err(|error| session_sql_error("decode created_at_ms", error))
        .and_then(|value| {
            i64_to_u64(value, "created_at_ms")
                .map_err(|message| SessionStoreError::Store { message })
        })?;
    let updated_at_ms = row
        .try_get::<i64, _>("updated_at_ms")
        .map_err(|error| session_sql_error("decode updated_at_ms", error))
        .and_then(|value| {
            i64_to_u64(value, "updated_at_ms")
                .map_err(|message| SessionStoreError::Store { message })
        })?;
    let head = session_position_from_i64(head_seq)?;
    let origin = session_origin_from_row(row)?;

    let engine = match row
        .try_get::<&str, _>("engine")
        .map_err(|e| session_sql_error("decode session engine", e))?
    {
        "core" => SessionEngine::Core,
        "external" => SessionEngine::External,
        other => {
            return Err(SessionStoreError::Store {
                message: format!("unknown session engine {other}"),
            });
        }
    };
    Ok(SessionRecord {
        engine,
        revision: i64_to_u64(
            row.try_get("revision")
                .map_err(|e| session_sql_error("decode revision", e))?,
            "revision",
        )
        .map_err(|message| SessionStoreError::Store { message })?,
        summary,
        session_id,
        display_name,
        display_name_source,
        metadata,
        lifecycle_status,
        closed_at_seq,
        closed_at_ms,
        activity,
        retention_root_session_id,
        delete_after_close_ms,
        delete_at_ms,
        lifecycle_controlled,
        head,
        source_session_id,
        source_seq,
        origin,
        created_at_ms,
        updated_at_ms,
    })
}

fn decode_summary(
    value: Option<serde_json::Value>,
) -> Result<(SessionActivity, harness::storage::summary::SessionSummary), SessionStoreError> {
    #[derive(Default, serde::Deserialize)]
    struct SummaryRow {
        activity: SessionActivity,
        phase: Option<String>,
        since_ms: Option<u64>,
        summary_json: harness::storage::summary::SessionSummary,
    }
    let stored: SummaryRow = value
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| SessionStoreError::Store {
            message: format!("decode summary: {error}"),
        })?
        .unwrap_or_default();
    let mut summary = stored.summary_json;
    summary.activity_phase = stored.phase;
    summary.activity_since_ms = stored.since_ms;
    Ok((stored.activity, summary))
}

/// Metadata maps travel as jsonb objects; the column keeps a
/// `jsonb_typeof = 'object'` check, so an encoding failure is a store bug.
fn metadata_json(
    metadata: &BTreeMap<String, String>,
) -> Result<serde_json::Value, SessionStoreError> {
    serde_json::to_value(metadata).map_err(|error| SessionStoreError::Store {
        message: format!("encode session metadata: {error}"),
    })
}

fn session_origin_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<Option<SessionOrigin>, SessionStoreError> {
    let origin_json = row
        .try_get::<Option<serde_json::Value>, _>("origin_json")
        .map_err(|error| session_sql_error("decode session origin", error))?;
    origin_json
        .map(|value| {
            serde_json::from_value::<SessionOrigin>(value).map_err(|error| {
                SessionStoreError::Store {
                    message: format!("decode session origin: {error}"),
                }
            })
        })
        .transpose()
}

/// Bind-ready projection of an optional origin: the whole document plus the
/// two denormalized keys the queries need; all `None` for a root.
struct OriginColumns {
    json: Option<serde_json::Value>,
    parent_session_id: Option<String>,
}

impl OriginColumns {
    fn from_origin(origin: Option<&SessionOrigin>) -> Result<Self, SessionStoreError> {
        let Some(origin) = origin else {
            return Ok(Self {
                json: None,
                parent_session_id: None,
            });
        };
        Ok(Self {
            json: Some(
                serde_json::to_value(origin).map_err(|error| SessionStoreError::Store {
                    message: format!("encode session origin: {error}"),
                })?,
            ),
            parent_session_id: Some(origin.parent_session_id.as_str().to_owned()),
        })
    }
}

/// Slots held in the tree that gave the work.
async fn active_assignments_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    root_session_id: &SessionId,
) -> Result<u64, SessionStoreError> {
    let busy: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM session_assignments
         WHERE universe_id = $1 AND caller_root_session_id = $2 AND NOT released",
    )
    .bind(universe_id)
    .bind(root_session_id.as_str())
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| session_sql_error("count outstanding assignments", error))?;
    Ok(u64::try_from(busy).unwrap_or(u64::MAX))
}

/// Take claimed work. If the claim was given up first, the work must not start. If this
/// wins, whoever gives it up afterwards finds the accepted run.
async fn accept_assignment(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    session_id: &SessionId,
    submission_id: &harness::SubmissionId,
    run_id: u64,
) -> Result<(), SessionStoreError> {
    let accepted = sqlx::query(
        "UPDATE session_assignments SET run_id = $4
         WHERE universe_id = $1 AND target_session_id = $2 AND submission_id = $3 AND NOT released",
    )
    .bind(universe_id)
    .bind(session_id.as_str())
    .bind(submission_id.as_str())
    .bind(u64_to_i64(run_id, "assignment run ID")?)
    .execute(&mut **tx)
    .await
    .map_err(|error| session_sql_error("accept assignment", error))?;
    if accepted.rows_affected() == 0 {
        return Err(SessionStoreError::SubagentAssignmentConflict {
            session_id: session_id.clone(),
        });
    }
    Ok(())
}

/// Ended runs release their assignments, and a closed session all that it gave or got.
/// Both sides can close at once, so rows are locked in one order. Any session row that the
/// transaction still needs has to be locked before.
async fn release_ended_assignments(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    session_id: &SessionId,
    committed: &[StoredSessionEntry],
    closed: bool,
) -> Result<(), SessionStoreError> {
    let mut ended_runs = Vec::new();
    for entry in committed {
        if is_terminal_run_entry(entry)
            && let Some(AssignmentEvent::Ended { run_id }) = assignment_event(&entry.event)?
        {
            ended_runs.push(u64_to_i64(run_id, "ended run ID")?);
        }
    }
    if ended_runs.is_empty() && !closed {
        return Ok(());
    }
    sqlx::query(
        "WITH ended AS (
             SELECT execution_id FROM session_assignments
             WHERE universe_id = $1 AND NOT released
               AND ((target_session_id = $2 AND ($4 OR run_id = ANY($3)))
                 OR ($4 AND caller_session_id = $2))
             ORDER BY execution_id FOR UPDATE
         )
         UPDATE session_assignments a SET released = true FROM ended
         WHERE a.universe_id = $1 AND a.execution_id = ended.execution_id",
    )
    .bind(universe_id)
    .bind(session_id.as_str())
    .bind(&ended_runs)
    .bind(closed)
    .execute(&mut **tx)
    .await
    .map_err(|error| session_sql_error("release ended assignments", error))?;
    Ok(())
}

fn session_lifecycle_status_str(status: SessionLifecycleStatus) -> &'static str {
    match status {
        SessionLifecycleStatus::New => "new",
        SessionLifecycleStatus::Open => "open",
        SessionLifecycleStatus::Closed => "closed",
    }
}

fn session_lifecycle_status_from_str(
    value: &str,
) -> Result<SessionLifecycleStatus, SessionStoreError> {
    match value {
        "new" => Ok(SessionLifecycleStatus::New),
        "open" => Ok(SessionLifecycleStatus::Open),
        "closed" => Ok(SessionLifecycleStatus::Closed),
        other => Err(SessionStoreError::Store {
            message: format!("decode session lifecycle status: unknown value {other:?}"),
        }),
    }
}

fn optional_event_seq_to_i64(
    seq: Option<EventSeq>,
    field: &'static str,
) -> Result<Option<i64>, SessionStoreError> {
    seq.map(|seq| u64_to_i64(seq.as_u64(), field)).transpose()
}

fn optional_u64_to_i64(value: Option<u64>, field: &str) -> Result<Option<i64>, SessionStoreError> {
    value.map(|value| u64_to_i64(value, field)).transpose()
}

fn optional_i64_to_u64(value: Option<i64>, field: &str) -> Result<Option<u64>, SessionStoreError> {
    value
        .map(|value| {
            i64_to_u64(value, field).map_err(|message| SessionStoreError::Store { message })
        })
        .transpose()
}

fn optional_event_seq_from_i64(seq: Option<i64>) -> Result<Option<EventSeq>, SessionStoreError> {
    seq.map(|seq| {
        i64_to_u64(seq, "source_seq")
            .map(EventSeq::new)
            .map_err(|message| SessionStoreError::Store { message })
    })
    .transpose()
}

fn session_entry_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<StoredSessionEntry, SessionStoreError> {
    let entry_json: serde_json::Value = row
        .try_get("entry_json")
        .map_err(|error| session_sql_error("decode session event json", error))?;
    serde_json::from_value::<StoredSessionEntry>(entry_json).map_err(|error| {
        SessionStoreError::Store {
            message: format!("decode session event entry: {error}"),
        }
    })
}

async fn update_display_name(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    record: &mut SessionRecord,
    name: Option<String>,
    source: Option<DisplayNameSource>,
) -> Result<bool, SessionStoreError> {
    let source = name.as_ref().and(source);
    if record.display_name == name && record.display_name_source == source {
        return Ok(false);
    }
    sqlx::query("UPDATE sessions SET display_name=$3, display_name_source=$4, revision=revision+1 WHERE universe_id=$1 AND session_id=$2")
        .bind(universe_id)
        .bind(record.session_id.as_str())
        .bind(name.as_deref())
        .bind(source.map(DisplayNameSource::as_str))
        .execute(&mut **tx)
        .await
        .map_err(|error| session_sql_error("set session name", error))?;
    record.display_name = name;
    record.display_name_source = source;
    record.revision += 1;
    Ok(true)
}

/// Lock the catalog first, then read the summary from a fresh statement snapshot.
/// A SELECT FOR UPDATE can wait for a newer catalog row while its subqueries
/// still see the old summary; using that pair would lose committed display state.
async fn lock_session(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    session_id: &SessionId,
    action: &'static str,
) -> Result<SessionRecord, SessionStoreError> {
    let mut record = lock_session_catalog(tx, universe_id, session_id, action).await?;
    load_summary_in_tx(tx, universe_id, &mut record).await?;
    Ok(record)
}

async fn load_summary_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    record: &mut SessionRecord,
) -> Result<(), SessionStoreError> {
    let value = sqlx::query_scalar(
        "SELECT to_jsonb(ss) FROM session_summary ss WHERE universe_id=$1 AND session_id=$2",
    )
    .bind(universe_id)
    .bind(record.session_id.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| session_sql_error("load locked session summary", error))?;
    (record.activity, record.summary) = decode_summary(value)?;
    Ok(())
}

pub(crate) async fn lock_session_catalog(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    session_id: &SessionId,
    action: &'static str,
) -> Result<SessionRecord, SessionStoreError> {
    let query = format!(
        r#"
        SELECT {SESSION_COLUMNS}, {NO_SUMMARY}
        FROM sessions
        WHERE universe_id = $1 AND session_id = $2 AND deleted_at_ms IS NULL
        FOR UPDATE
        "#,
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(universe_id)
        .bind(session_id.as_str())
        .fetch_optional(&mut **tx)
        .await
        .map_err(|error| session_sql_error(action, error))?;
    let Some(row) = row else {
        return Err(SessionStoreError::SessionNotFound {
            session_id: session_id.clone(),
        });
    };
    session_record_from_row(&row)
}

async fn append_events_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    mut record: SessionRecord,
    events: Vec<UncommittedStoredEvent>,
) -> Result<(SessionRecord, Vec<StoredSessionEntry>), SessionStoreError> {
    let projection_before = (record.activity, record.summary.clone());
    let mut committed = Vec::with_capacity(events.len());
    let mut embedded = EmbeddedBlobRefs::default();
    for event in events {
        record.engine.validate_event(&event)?;
        // A fork's inherited events are indexed under the source, outside
        // the local unique constraint. Its prefix is immutable.
        if record.source_seq.is_some()
            && let Some(id) = harness::storage::session::native_submission_key(&event)
            && sqlx::query(NATIVE_SUBMISSION_SQL)
                .bind(universe_id)
                .bind(record.session_id.as_str())
                .bind(id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(|error| session_sql_error("check fork submission", error))?
                .is_some()
        {
            return Err(SessionStoreError::DataRejected {
                message: "duplicate native submission ID".into(),
            });
        }
        if let Some(AssignmentEvent::Accepted {
            run_id,
            submission_id,
        }) = assignment_event(&event.event)?
        {
            accept_assignment(tx, universe_id, &record.session_id, &submission_id, run_id).await?;
        }
        let next_seq = EventSeq::new(
            record
                .head
                .as_ref()
                .map_or(1, |position| position.seq.as_u64().saturating_add(1)),
        );
        let position = SessionPosition { seq: next_seq };
        let entry = StoredSessionEntry {
            position: position.clone(),
            observed_at_ms: event.observed_at_ms,
            joins: event.joins,
            event: event.event,
        };
        let entry_json =
            serde_json::to_value(&entry).map_err(|error| SessionStoreError::Store {
                message: format!("serialize session entry: {error}"),
            })?;
        embedded.observe(&entry.event)?;
        sqlx::query(
            r#"
            INSERT INTO session_events (universe_id, session_id, entry_json)
            VALUES ($1, $2, $3)
            "#,
        )
        .bind(universe_id)
        .bind(record.session_id.as_str())
        .bind(entry_json)
        .execute(&mut **tx)
        .await
        .map_err(|error| {
            if error.as_database_error().and_then(|e| e.constraint())
                == Some("session_events_native_submission_idx")
            {
                SessionStoreError::DataRejected {
                    message: "duplicate native submission ID".into(),
                }
            } else {
                session_sql_error("insert session event", error)
            }
        })?;
        crate::drafts::retire_on_commit(tx, universe_id, &record.session_id, &entry).await?;
        record.head = Some(position);
        record.updated_at_ms = entry.observed_at_ms;
        committed.push(entry);
    }
    embedded
        .record_roots(tx, universe_id, &record.session_id)
        .await?;

    if !committed.is_empty() {
        for entry in &committed {
            project_summary_in_tx(tx, universe_id, &mut record, entry).await?;
        }
        if (record.activity, &record.summary) != (projection_before.0, &projection_before.1) {
            write_summary(tx, universe_id, &record).await?;
        }
        write_session_projection(tx, universe_id, &record).await?;
    }
    Ok((record, committed))
}

async fn write_session_projection(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    record: &SessionRecord,
) -> Result<(), SessionStoreError> {
    sqlx::query(
        "UPDATE sessions SET head_seq=$3, updated_at_ms=$4, lifecycle_status=$5,
            closed_at_seq=$6, lifecycle_controlled=$7, closed_at_ms=$8, revision=$9
         WHERE universe_id=$1 AND session_id=$2 AND deleted_at_ms IS NULL",
    )
    .bind(universe_id)
    .bind(record.session_id.as_str())
    .bind(optional_event_seq_to_i64(
        record.head.as_ref().map(|head| head.seq),
        "head_seq",
    )?)
    .bind(u64_to_i64(record.updated_at_ms, "updated_at_ms")?)
    .bind(session_lifecycle_status_str(record.lifecycle_status))
    .bind(optional_event_seq_to_i64(
        record.closed_at_seq,
        "closed_at_seq",
    )?)
    .bind(record.lifecycle_controlled)
    .bind(optional_u64_to_i64(record.closed_at_ms, "closed_at_ms")?)
    .bind(u64_to_i64(record.revision, "revision")?)
    .execute(&mut **tx)
    .await
    .map_err(|error| session_sql_error("write session projection", error))?;
    Ok(())
}

/// Distinct typed refs in an append. The store derives FK-backed roots inside
/// the append transaction; callers never register roots separately.
#[derive(Default)]
struct EmbeddedBlobRefs {
    refs: BTreeSet<BlobRef>,
}

impl EmbeddedBlobRefs {
    fn observe(&mut self, event: &StoredEvent) -> Result<(), SessionStoreError> {
        self.refs.extend(event_blob_roots(event)?);
        Ok(())
    }

    async fn record_roots(
        self,
        tx: &mut Transaction<'_, Postgres>,
        universe_id: Uuid,
        session_id: &SessionId,
    ) -> Result<(), SessionStoreError> {
        if self.refs.is_empty() {
            return Ok(());
        }
        let candidates = self
            .refs
            .iter()
            .map(|blob_ref| blob_ref.as_str()[7..].to_owned())
            .collect::<Vec<_>>();
        let missing: Vec<String> = sqlx::query_scalar(
            r#"
            WITH requested AS (
                SELECT digest FROM unnest($3::text[]) AS candidate(digest)
                WHERE NOT EXISTS (
                    SELECT 1 FROM cas_session_roots r
                    WHERE r.universe_id = $1 AND r.session_id = $2
                      AND r.digest = candidate.digest
                )
            ), held AS MATERIALIZED (
                SELECT b.digest FROM cas_blobs b
                JOIN requested r ON r.digest = b.digest
                WHERE b.universe_id = $1
                ORDER BY b.digest
                FOR KEY SHARE OF b
            ), inserted AS (
                INSERT INTO cas_session_roots (universe_id, session_id, digest)
                SELECT $1, $2, digest FROM held
                ON CONFLICT DO NOTHING
            )
            SELECT 'sha256:' || digest FROM requested
            WHERE digest NOT IN (SELECT digest FROM held)
            ORDER BY digest
            "#,
        )
        .bind(universe_id)
        .bind(session_id.as_str())
        .bind(&candidates)
        .fetch_all(&mut **tx)
        .await
        .map_err(|error| session_sql_error("record event blob roots", error))?;
        if missing.is_empty() {
            return Ok(());
        }
        Err(SessionStoreError::MissingBlobs {
            session_id: session_id.clone(),
            blob_refs: missing
                .into_iter()
                .map(BlobRef::parse)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| SessionStoreError::Store {
                    message: format!("decode missing blob ref: {error}"),
                })?,
        })
    }
}

impl PgStore {
    pub async fn session_is_deleted(&self, session_id: &str) -> Result<bool, SessionStoreError> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE universe_id=$1 AND session_id=$2 AND deleted_at_ms IS NOT NULL)")
            .bind(self.config.universe_id).bind(session_id).fetch_one(&self.pool).await
            .map_err(|error| session_sql_error("check deleted session", error))
    }
}

/// Administrative purge requires prior soft deletion.
#[derive(Debug, thiserror::Error)]
pub enum PurgeSessionError {
    #[error("session {session_id} must be soft-deleted before permanent deletion")]
    NotDeleted { session_id: String },
    #[error("postgres failure: {0}")]
    Postgres(#[from] sqlx::Error),
}

impl PgStore {
    /// Administrative metadata only; ordinary lists never include these rows.
    pub async fn list_deleted_sessions(
        &self,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<(String, Option<String>, i64)>, sqlx::Error> {
        sqlx::query_as("SELECT session_id, display_name, deleted_at_ms FROM sessions WHERE universe_id=$1 AND deleted_at_ms IS NOT NULL AND ($2::text IS NULL OR session_id > $2) ORDER BY session_id LIMIT $3")
            .bind(self.config.universe_id).bind(after).bind(limit).fetch_all(&self.pool).await
    }

    /// Removes a soft-deleted history subtree. Foreign keys release its events,
    /// checkpoints and CAS roots; shared blobs remain governed by normal GC.
    pub async fn purge_deleted_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<String>, PurgeSessionError> {
        let mut tx = self.pool.begin().await?;
        // Match creation/deletion lock order, including a still-visible ancestor.
        sqlx::query("SELECT session_id FROM sessions WHERE universe_id=$1 AND session_id=(SELECT retention_root_session_id FROM sessions WHERE universe_id=$1 AND session_id=$2) FOR UPDATE")
            .bind(self.config.universe_id).bind(session_id).fetch_optional(&mut *tx).await?;
        let rows: Vec<(String, Option<i64>, i64)> = sqlx::query_as(r#"
            WITH RECURSIVE tree(session_id) AS (
                SELECT session_id FROM sessions WHERE universe_id=$1 AND session_id=$2
                UNION
                SELECT child.session_id FROM sessions child JOIN tree parent
                  ON (child.source_seq IS NOT NULL AND child.source_session_id=parent.session_id)
                  OR child.origin_parent_session_id=parent.session_id
                WHERE child.universe_id=$1
            )
            SELECT session_id, deleted_at_ms, revision FROM sessions WHERE universe_id=$1 AND session_id IN (SELECT session_id FROM tree)
            ORDER BY session_id FOR UPDATE
        "#).bind(self.config.universe_id).bind(session_id).fetch_all(&mut *tx).await?;
        for (id, deleted_at, _) in &rows {
            if deleted_at.is_none() {
                return Err(PurgeSessionError::NotDeleted {
                    session_id: id.clone(),
                });
            }
        }
        let ids: Vec<String> = rows.iter().map(|(id, _, _)| id.clone()).collect();
        sqlx::query("DELETE FROM sessions WHERE universe_id=$1 AND session_id=ANY($2)")
            .bind(self.config.universe_id)
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.publish_session_revisions(
            rows.into_iter()
                .map(|(id, _, revision)| (id, revision.saturating_add(1)))
                .collect(),
        );
        Ok(ids)
    }
}

impl PgStore {
    /// Both modes atomically enforce lifecycle, cascade and audience constraints.
    pub async fn delete_closed_sessions_with_options(
        &self,
        request: DeleteClosedSessions,
        soft_delete: bool,
        shared_only: bool,
    ) -> Result<DeleteClosedSessionsResult, SessionStoreError> {
        let target_snapshot = self
            .load_session(&request.session_id)
            .await?
            .ok_or_else(|| SessionStoreError::SessionNotFound {
                session_id: request.session_id.clone(),
            })?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| session_sql_error("begin delete session transaction", error))?;
        let root = lock_session(
            &mut tx,
            self.config.universe_id,
            &target_snapshot.retention_root_session_id,
            "lock retention root for delete",
        )
        .await?;
        let target = if target_snapshot.session_id == root.session_id {
            root
        } else {
            lock_session(
                &mut tx,
                self.config.universe_id,
                &request.session_id,
                "lock session for delete",
            )
            .await?
        };
        if let Some(now_ms) = request.due_at_or_before_ms
            && (target.retention_root_session_id != target.session_id
                || !target
                    .delete_at_ms
                    .is_some_and(|deadline| deadline <= now_ms))
        {
            return Err(SessionStoreError::SessionRetentionNotDue {
                session_id: target.session_id,
            });
        }

        let session_ids: Vec<String> = sqlx::query_scalar(
            r#"
            WITH RECURSIVE tree(session_id) AS (
                SELECT $2::text
                UNION
                SELECT child.session_id
                FROM sessions AS child
                JOIN tree AS parent
                  ON (child.source_seq IS NOT NULL
                      AND child.source_session_id = parent.session_id)
                  OR child.origin_parent_session_id = parent.session_id
                WHERE child.universe_id = $1 AND (NOT $3 OR child.deleted_at_ms IS NULL)
            )
            SELECT session_id FROM tree ORDER BY session_id
            "#,
        )
        .bind(self.config.universe_id)
        .bind(request.session_id.as_str())
        .bind(soft_delete)
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| session_sql_error("list session retention subtree", error))?;
        if !request.cascade && session_ids.len() > 1 {
            return Err(SessionStoreError::SessionHasChildren {
                session_id: request.session_id,
            });
        }
        let selected_ids = if request.cascade {
            session_ids
        } else {
            vec![request.session_id.as_str().to_owned()]
        };
        let query = format!(
            r#"
            SELECT {SESSION_COLUMNS}, {NO_SUMMARY}
            FROM sessions
            WHERE universe_id = $1 AND session_id = ANY($2) AND (NOT $3 OR deleted_at_ms IS NULL)
            ORDER BY session_id
            FOR UPDATE
            "#,
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(&selected_ids)
            .bind(soft_delete)
            .fetch_all(&mut *tx)
            .await
            .map_err(|error| session_sql_error("lock session retention subtree", error))?;
        let records = rows
            .iter()
            .map(session_record_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        for record in &records {
            if record.lifecycle_status != SessionLifecycleStatus::Closed {
                let error = if record.session_id == request.session_id {
                    SessionStoreError::SessionNotClosed {
                        session_id: record.session_id.clone(),
                        lifecycle_status: record.lifecycle_status,
                    }
                } else {
                    SessionStoreError::SessionTreeNotClosed {
                        session_id: record.session_id.clone(),
                        lifecycle_status: record.lifecycle_status,
                    }
                };
                return Err(error);
            }
        }
        if shared_only {
            let query = format!(
                "SELECT EXISTS(SELECT 1 FROM sessions s {} WHERE s.universe_id=$1 AND s.session_id=ANY($2) AND {} <> 'universe')",
                crate::access::SESSION_ROOT_JOIN,
                crate::access::SESSION_VISIBILITY
            );
            let has_private: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
                .bind(self.config.universe_id)
                .bind(&selected_ids)
                .fetch_one(&mut *tx)
                .await
                .map_err(|error| session_sql_error("check deletion audience", error))?;
            if has_private {
                return Err(SessionStoreError::SessionNotFound {
                    session_id: request.session_id,
                });
            }
        }
        // A configuration-only clone keeps no history dependency and must
        // not expose a link to a session that has disappeared.
        sqlx::query("UPDATE sessions SET source_session_id = NULL WHERE universe_id=$1 AND source_session_id=ANY($2) AND source_seq IS NULL")
            .bind(self.config.universe_id).bind(&selected_ids).execute(&mut *tx).await
            .map_err(|error| session_sql_error("detach deleted clone sources", error))?;
        let bot_ids: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT owner.bot_id FROM sessions s
             JOIN bot_sessions owner ON owner.universe_id = s.universe_id
               AND owner.root_session_id = s.root_session_id
             WHERE s.universe_id = $1 AND s.session_id = ANY($2)",
        )
        .bind(self.config.universe_id)
        .bind(&selected_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| session_sql_error("read deleted bot owners", error))?;
        if soft_delete {
            sqlx::query(
                "UPDATE sessions SET deleted_at_ms = $3, revision=revision+1 WHERE universe_id = $1 AND session_id = ANY($2) AND deleted_at_ms IS NULL",
            )
            .bind(self.config.universe_id)
            .bind(&selected_ids)
            .bind(crate::shared::unix_now_ms())
            .execute(&mut *tx)
            .await
            .map_err(|error| session_sql_error("soft delete session subtree", error))?;
        } else {
            sqlx::query("DELETE FROM sessions WHERE universe_id = $1 AND session_id = ANY($2)")
                .bind(self.config.universe_id)
                .bind(&selected_ids)
                .execute(&mut *tx)
                .await
                .map_err(|error| session_sql_error("permanently delete session subtree", error))?;
        }
        tx.commit()
            .await
            .map_err(|error| session_sql_error("commit delete session", error))?;
        let deleted_session_ids = selected_ids
            .into_iter()
            .map(SessionId::parse)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| SessionStoreError::Store {
                message: format!("decode deleted session id: {error}"),
            })?;
        for record in &records {
            let mut record = record.clone();
            record.revision += 1;
            self.publish_session(&record, None);
        }
        for id in bot_ids {
            self.changed(crate::changes::ChangeKind::Bot, id);
        }
        Ok(DeleteClosedSessionsResult {
            target,
            deleted_session_ids,
        })
    }
}

async fn project_summary_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    record: &mut SessionRecord,
    entry: &StoredSessionEntry,
) -> Result<(), SessionStoreError> {
    let mut texts = BTreeMap::new();
    for message in harness::storage::summary::message_entries(entry) {
        if !harness::storage::summary::is_user_text(&message) {
            continue;
        }
        let blob_ref = &message.content.content_ref;
        let prefix: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT substring(inline_bytes FROM 1 FOR 4096) FROM cas_blobs WHERE universe_id=$1 AND digest=$2 AND inline_bytes IS NOT NULL",
        ).bind(universe_id).bind(blob_ref.as_str().trim_start_matches("sha256:")).fetch_optional(&mut **tx).await
            .map_err(|error| session_sql_error("read message preview", error))?;
        if let Some(prefix) = prefix {
            let length =
                std::str::from_utf8(&prefix).map_or_else(|error| error.valid_up_to(), str::len);
            texts.insert(
                blob_ref.clone(),
                String::from_utf8_lossy(&prefix[..length]).into_owned(),
            );
        }
    }
    harness::storage::summary::project_summary(record, entry, |message| {
        texts.get(&message.content.content_ref).cloned()
    });
    Ok(())
}

async fn write_summary(
    tx: &mut Transaction<'_, Postgres>,
    universe: Uuid,
    record: &SessionRecord,
) -> Result<(), SessionStoreError> {
    let mut json =
        serde_json::to_value(&record.summary).map_err(|error| SessionStoreError::Store {
            message: error.to_string(),
        })?;
    // Queryable activity fields have columns; the JSON holds the remaining display details.
    if let Some(fields) = json.as_object_mut() {
        fields.remove("activity_phase");
        fields.remove("activity_since_ms");
    }
    let activity = match record.activity {
        SessionActivity::Idle => "idle",
        SessionActivity::Working => "working",
        SessionActivity::Waiting => "waiting",
    };
    sqlx::query(
        "INSERT INTO session_summary (universe_id, session_id, activity, phase, since_ms, summary_json)
         VALUES ($1,$2,$3,$4,$5,$6)
         ON CONFLICT (universe_id,session_id) DO UPDATE
         SET activity=EXCLUDED.activity, phase=EXCLUDED.phase, since_ms=EXCLUDED.since_ms, summary_json=EXCLUDED.summary_json
         WHERE (session_summary.activity,session_summary.phase,session_summary.since_ms,session_summary.summary_json)
            IS DISTINCT FROM (EXCLUDED.activity,EXCLUDED.phase,EXCLUDED.since_ms,EXCLUDED.summary_json)")
        .bind(universe).bind(record.session_id.as_str()).bind(activity)
        .bind(record.summary.activity_phase.as_deref())
        .bind(optional_u64_to_i64(record.summary.activity_since_ms, "activity since_ms")?)
        .bind(json).execute(&mut **tx).await
        .map_err(|error| session_sql_error("write session summary", error))?;
    Ok(())
}

impl PgStore {
    pub(crate) fn publish_session(&self, record: &SessionRecord, seq: Option<u64>) {
        let mut change = crate::changes::Change::new(
            self.config.universe_id,
            crate::changes::ChangeKind::Session,
            record.session_id.as_str(),
        );
        change.seq = seq;
        change.rev = Some(record.revision);
        self.changes.publish(change);
    }
}

/// Capture the invalidation target before committing or deleting the row.
async fn session_bot_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    session_id: &SessionId,
) -> Result<Option<String>, SessionStoreError> {
    sqlx::query_scalar(
        "SELECT owner.bot_id FROM sessions s
         LEFT JOIN bot_sessions owner ON owner.universe_id = s.universe_id
           AND owner.root_session_id = s.root_session_id
         WHERE s.universe_id = $1 AND s.session_id = $2",
    )
    .bind(universe_id)
    .bind(session_id.as_str())
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| session_sql_error("read session bot owner", error))
}

async fn bump_retention_descendants(
    tx: &mut Transaction<'_, Postgres>,
    universe: Uuid,
    record: &SessionRecord,
) -> Result<Vec<(String, i64)>, SessionStoreError> {
    if record.retention_root_session_id != record.session_id {
        return Ok(Vec::new());
    }
    sqlx::query_as("UPDATE sessions SET revision=revision+1 WHERE universe_id=$1 AND retention_root_session_id=$2 AND session_id<>$2 AND deleted_at_ms IS NULL RETURNING session_id,revision")
        .bind(universe).bind(record.session_id.as_str()).fetch_all(&mut **tx).await.map_err(|error| session_sql_error("invalidate inherited retention", error))
}
impl PgStore {
    fn publish_session_revisions(&self, rows: Vec<(String, i64)>) {
        for (id, revision) in rows {
            let mut change = crate::changes::Change::new(
                self.config.universe_id,
                crate::changes::ChangeKind::Session,
                id,
            );
            change.rev = u64::try_from(revision).ok();
            self.changes.publish(change);
        }
    }
}
