use api::{
    AgentProfile, AgentProfileInput, AgentProfileRevisionSummary, AgentProfileSummary, ProfileId,
};
use async_trait::async_trait;
use profiles::{
    AgentProfileExt, AgentProfileInputExt, ProfileError, ProfileStore, SavedAgentProfile,
};
use sqlx::Row;

use crate::PgStore;

/// A profile at one of its revisions, of `agent_profiles p` and
/// `agent_profile_revisions r`.
const PROFILE_COLUMNS: &str = "p.profile_id, p.created_at_ms, r.revision, r.display_name, \
    r.description, r.document_json, r.saved_at_ms AS updated_at_ms";

/// What a save requires of a profile that is there already.
enum SaveGuard {
    Absent,
    Revision(u64),
    Any,
}

#[async_trait]
impl ProfileStore for PgStore {
    async fn create_agent_profile(
        &self,
        profile: AgentProfileInput,
        now_ms: i64,
    ) -> Result<AgentProfile, ProfileError> {
        self.save_agent_profile(profile, SaveGuard::Absent, now_ms)
            .await
            .map(|saved| saved.profile)
    }

    async fn put_agent_profile(
        &self,
        profile: AgentProfileInput,
        expected_revision: Option<u64>,
        now_ms: i64,
    ) -> Result<SavedAgentProfile, ProfileError> {
        let guard = expected_revision.map_or(SaveGuard::Any, SaveGuard::Revision);
        self.save_agent_profile(profile, guard, now_ms).await
    }

    async fn read_agent_profile(
        &self,
        profile_id: &ProfileId,
    ) -> Result<AgentProfile, ProfileError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {PROFILE_COLUMNS}
             FROM agent_profiles p
             JOIN agent_profile_revisions r
               ON r.universe_id = p.universe_id AND r.profile_id = p.profile_id
              AND r.revision = p.current_revision
             WHERE p.universe_id = $1 AND p.profile_id = $2 AND p.deleted_at_ms IS NULL"
        )))
        .bind(self.config.universe_id)
        .bind(profile_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| profile_sql_error("read profile", error))?;
        match row {
            Some(row) => profile_from_row(&row),
            None => Err(ProfileError::NotFound {
                profile_id: profile_id.clone(),
            }),
        }
    }

    async fn read_agent_profile_revision(
        &self,
        profile_id: &ProfileId,
        revision: u64,
    ) -> Result<AgentProfile, ProfileError> {
        let row = read_revision(
            &self.pool,
            self.config.universe_id,
            profile_id,
            i64::try_from(revision).unwrap_or(i64::MAX),
        )
        .await?;
        match row {
            Some(profile) => Ok(profile),
            None => {
                self.require_agent_profile_id(profile_id).await?;
                Err(ProfileError::RevisionNotFound {
                    profile_id: profile_id.clone(),
                    revision,
                })
            }
        }
    }

    async fn list_agent_profiles(&self) -> Result<Vec<AgentProfileSummary>, ProfileError> {
        let rows: Vec<(String, Option<String>, Option<String>, i64, i64)> = sqlx::query_as(
            "SELECT p.profile_id, r.display_name, r.description, r.revision, r.saved_at_ms
             FROM agent_profiles p
             JOIN agent_profile_revisions r
               ON r.universe_id = p.universe_id AND r.profile_id = p.profile_id
              AND r.revision = p.current_revision
             WHERE p.universe_id = $1 AND p.deleted_at_ms IS NULL
             ORDER BY p.updated_at_ms DESC, p.profile_id",
        )
        .bind(self.config.universe_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| profile_sql_error("list profiles", error))?;

        rows.into_iter()
            .map(
                |(profile_id, display_name, description, revision, updated_at_ms)| {
                    Ok(AgentProfileSummary {
                        profile_id: decode_profile_id(profile_id)?,
                        display_name,
                        description,
                        revision: i64_to_u64(revision, "revision")?,
                        updated_at_ms,
                    })
                },
            )
            .collect()
    }

    async fn list_agent_profile_revisions(
        &self,
        profile_id: &ProfileId,
        before: Option<u64>,
        limit: u32,
    ) -> Result<Vec<AgentProfileRevisionSummary>, ProfileError> {
        let rows: Vec<(i64, Option<String>, Option<String>, i64)> = sqlx::query_as(
            "SELECT revision, display_name, description, saved_at_ms
             FROM agent_profile_revisions
             WHERE universe_id = $1 AND profile_id = $2 AND ($3::bigint IS NULL OR revision < $3)
             ORDER BY revision DESC LIMIT $4",
        )
        .bind(self.config.universe_id)
        .bind(profile_id.as_str())
        .bind(before.map(|before| i64::try_from(before).unwrap_or(i64::MAX)))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(|error| profile_sql_error("list profile revisions", error))?;
        if rows.is_empty() {
            // Tell an unknown profile from the end of the list.
            self.require_agent_profile_id(profile_id).await?;
        }
        rows.into_iter()
            .map(|(revision, display_name, description, saved_at_ms)| {
                Ok(AgentProfileRevisionSummary {
                    revision: i64_to_u64(revision, "revision")?,
                    display_name,
                    description,
                    saved_at_ms,
                })
            })
            .collect()
    }

    async fn delete_agent_profile(
        &self,
        profile_id: &ProfileId,
        now_ms: i64,
    ) -> Result<AgentProfile, ProfileError> {
        self.require_active_universe()
            .await
            .map_err(|error| profile_store_error("ensure universe", error))?;
        let revision: Option<i64> = sqlx::query_scalar(
            "UPDATE agent_profiles SET deleted_at_ms = $3
             WHERE universe_id = $1 AND profile_id = $2 AND deleted_at_ms IS NULL
             RETURNING current_revision",
        )
        .bind(self.config.universe_id)
        .bind(profile_id.as_str())
        .bind(now_ms)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| profile_sql_error("delete profile", error))?;
        let Some(revision) = revision else {
            return Err(ProfileError::NotFound {
                profile_id: profile_id.clone(),
            });
        };
        self.read_agent_profile_revision(profile_id, i64_to_u64(revision, "revision")?)
            .await
    }
}

impl PgStore {
    /// The one way that a profile is written. The row of the profile stays locked until the
    /// revision is in, so that savers take turns and each gets a number of its own.
    async fn save_agent_profile(
        &self,
        input: AgentProfileInput,
        guard: SaveGuard,
        now_ms: i64,
    ) -> Result<SavedAgentProfile, ProfileError> {
        self.require_active_universe()
            .await
            .map_err(|error| profile_store_error("ensure universe", error))?;
        let universe_id = self.config.universe_id;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| profile_sql_error("begin profile save", error))?;
        let is_new = sqlx::query(
            "INSERT INTO agent_profiles
                 (universe_id, profile_id, current_revision, created_at_ms, updated_at_ms)
             VALUES ($1, $2, 1, $3, $3)
             ON CONFLICT (universe_id, profile_id) DO NOTHING",
        )
        .bind(universe_id)
        .bind(input.profile_id.as_str())
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|error| profile_sql_error("insert profile", error))?
        .rows_affected()
            == 1;

        let record = if is_new {
            input.into_record(1, now_ms, now_ms)?
        } else {
            let (current_revision, created_at_ms, is_deleted): (i64, i64, bool) = sqlx::query_as(
                "SELECT current_revision, created_at_ms, deleted_at_ms IS NOT NULL
                 FROM agent_profiles
                 WHERE universe_id = $1 AND profile_id = $2
                 FOR NO KEY UPDATE",
            )
            .bind(universe_id)
            .bind(input.profile_id.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| profile_sql_error("lock profile", error))?;
            let actual = i64_to_u64(current_revision, "revision")?;
            if !is_deleted {
                match guard {
                    SaveGuard::Absent => {
                        return Err(ProfileError::AlreadyExists {
                            profile_id: input.profile_id,
                        });
                    }
                    SaveGuard::Revision(expected) if expected != actual => {
                        return Err(ProfileError::RevisionConflict {
                            profile_id: input.profile_id,
                            expected,
                            actual,
                        });
                    }
                    SaveGuard::Revision(_) | SaveGuard::Any => {}
                }
                // Read after the lock: a join would still see the revision from before it.
                match read_revision(&mut *tx, universe_id, &input.profile_id, current_revision)
                    .await
                {
                    Ok(Some(current)) if input.is_same_as(&current) => {
                        return Ok(SavedAgentProfile {
                            profile: current,
                            added: false,
                        });
                    }
                    // Whatever could not be read is replaced.
                    Ok(Some(_)) | Err(ProfileError::Unreadable { .. }) => {}
                    Ok(None) => {
                        return Err(ProfileError::Store {
                            message: format!("profile revision {actual} is missing"),
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
            let next = actual
                .checked_add(1)
                .ok_or_else(|| ProfileError::InvalidInput {
                    message: "profile revision exhausted".to_owned(),
                })?;
            let record = input.into_record(next, created_at_ms, now_ms)?;
            sqlx::query(
                "UPDATE agent_profiles
                 SET current_revision = $3, updated_at_ms = $4, deleted_at_ms = NULL
                 WHERE universe_id = $1 AND profile_id = $2",
            )
            .bind(universe_id)
            .bind(record.profile_id.as_str())
            .bind(u64_to_i64(record.revision, "revision")?)
            .bind(record.updated_at_ms)
            .execute(&mut *tx)
            .await
            .map_err(|error| profile_sql_error("update profile", error))?;
            record
        };

        let document_json =
            serde_json::to_value(&record.document).map_err(|error| ProfileError::Store {
                message: format!("serialize profile document: {error}"),
            })?;
        sqlx::query(
            "INSERT INTO agent_profile_revisions
                 (universe_id, profile_id, revision, display_name, description, document_json, saved_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(universe_id)
        .bind(record.profile_id.as_str())
        .bind(u64_to_i64(record.revision, "revision")?)
        .bind(record.display_name.as_deref())
        .bind(record.description.as_deref())
        .bind(document_json)
        .bind(record.updated_at_ms)
        .execute(&mut *tx)
        .await
        .map_err(|error| profile_sql_error("insert profile revision", error))?;
        tx.commit()
            .await
            .map_err(|error| profile_sql_error("commit profile save", error))?;
        Ok(SavedAgentProfile {
            profile: record,
            added: true,
        })
    }

    /// Whether the ID was ever used, also by a profile that was deleted since.
    async fn require_agent_profile_id(&self, profile_id: &ProfileId) -> Result<(), ProfileError> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM agent_profiles WHERE universe_id = $1 AND profile_id = $2)",
        )
        .bind(self.config.universe_id)
        .bind(profile_id.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|error| profile_sql_error("find profile", error))?;
        if exists {
            Ok(())
        } else {
            Err(ProfileError::NotFound {
                profile_id: profile_id.clone(),
            })
        }
    }
}

async fn read_revision(
    executor: impl sqlx::PgExecutor<'_>,
    universe_id: uuid::Uuid,
    profile_id: &ProfileId,
    revision: i64,
) -> Result<Option<AgentProfile>, ProfileError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PROFILE_COLUMNS}
         FROM agent_profiles p
         JOIN agent_profile_revisions r
           ON r.universe_id = p.universe_id AND r.profile_id = p.profile_id
         WHERE p.universe_id = $1 AND p.profile_id = $2 AND r.revision = $3"
    )))
    .bind(universe_id)
    .bind(profile_id.as_str())
    .bind(revision)
    .fetch_optional(executor)
    .await
    .map_err(|error| profile_sql_error("read profile revision", error))?;
    row.as_ref().map(profile_from_row).transpose()
}

fn profile_from_row(row: &sqlx::postgres::PgRow) -> Result<AgentProfile, ProfileError> {
    let profile_id_value: String = row
        .try_get("profile_id")
        .map_err(|error| profile_sql_error("decode profile id", error))?;
    let profile_id = decode_profile_id(profile_id_value)?;
    let revision: i64 = row
        .try_get("revision")
        .map_err(|error| profile_sql_error("decode profile revision", error))?;
    let document_json: serde_json::Value = row
        .try_get("document_json")
        .map_err(|error| profile_sql_error("decode profile document", error))?;
    let revision = i64_to_u64(revision, "revision")?;
    let unreadable = |message: String| ProfileError::Unreadable {
        profile_id: profile_id.clone(),
        revision,
        message,
    };
    let document =
        serde_json::from_value(document_json).map_err(|error| unreadable(error.to_string()))?;
    let profile = AgentProfile {
        profile_id: profile_id.clone(),
        display_name: row
            .try_get("display_name")
            .map_err(|error| profile_sql_error("decode profile display_name", error))?,
        description: row
            .try_get("description")
            .map_err(|error| profile_sql_error("decode profile description", error))?,
        revision,
        document,
        created_at_ms: row
            .try_get("created_at_ms")
            .map_err(|error| profile_sql_error("decode profile created_at_ms", error))?,
        updated_at_ms: row
            .try_get("updated_at_ms")
            .map_err(|error| profile_sql_error("decode profile updated_at_ms", error))?,
    };
    profile
        .validate()
        .map_err(|error| unreadable(error.to_string()))?;
    Ok(profile)
}

fn decode_profile_id(value: String) -> Result<ProfileId, ProfileError> {
    ProfileId::try_new(value).map_err(|error| ProfileError::Store {
        message: format!("decode profile id: {error}"),
    })
}

fn u64_to_i64(value: u64, name: &'static str) -> Result<i64, ProfileError> {
    i64::try_from(value).map_err(|_| ProfileError::InvalidInput {
        message: format!("{name} exceeds i64::MAX"),
    })
}

fn i64_to_u64(value: i64, name: &'static str) -> Result<u64, ProfileError> {
    u64::try_from(value).map_err(|_| ProfileError::Store {
        message: format!("{name} is negative"),
    })
}

fn profile_store_error(action: &str, error: crate::PgStoreError) -> ProfileError {
    ProfileError::Store {
        message: format!("{action}: {error}"),
    }
}

fn profile_sql_error(action: &str, error: sqlx::Error) -> ProfileError {
    ProfileError::Store {
        message: format!("{action}: {error}"),
    }
}
