use api::{ModelConfig, ProfileId, SessionEnvironment, SessionProfile};
use async_trait::async_trait;
use harness::{
    SubmissionId,
    session::SessionId,
    storage::{
        CreateSession, SessionEngine, SessionLifecycleStatus, SessionRecord, SessionStoreError,
    },
};
use profiles::{
    NewSessionConfig, ProfileFollowers, SessionConfigError, SessionConfigRecord,
    SessionConfigStore, SessionSource, WantedRevisions,
};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use crate::{
    PgStore,
    session::{AssignmentClaim, lock_session_catalog},
    shared::{i64_to_u64, session_sql_error},
};

const CONFIG_COLUMNS: &str = "profile_id, profile_revision, config_json, environment_id, directory, \
    model_provider_id, model_api_kind, model, revision, updated_at_ms";

/// The profile that a listed session `s` uses, joined as `st`.
pub(crate) const PROFILE_JOIN: &str = "LEFT JOIN session_configs st ON st.universe_id = s.universe_id AND st.session_id = s.session_id";
pub(crate) const PROFILE_COLUMNS: &str =
    "st.profile_id AS config_profile_id, st.profile_revision AS config_profile_revision";

#[async_trait]
impl SessionConfigStore for PgStore {
    async fn create_session_with_config(
        &self,
        session: CreateSession,
        engine: SessionEngine,
        config: Option<NewSessionConfig>,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.create_or_reserve_child(session, engine, config, None)
            .await
    }

    async fn reserve_subagent_assignment_with_config(
        &self,
        execution_id: &str,
        submission_id: &SubmissionId,
        child: CreateSession,
        engine: SessionEngine,
        existing: bool,
        config: Option<NewSessionConfig>,
    ) -> Result<SessionRecord, SessionStoreError> {
        let claim = AssignmentClaim {
            execution_id,
            submission_id,
            existing,
        };
        self.create_or_reserve_child(child, engine, config, Some(claim))
            .await
    }

    async fn read_session_config(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionConfigRecord>, SessionConfigError> {
        read_config(&self.pool, self.config.universe_id, session_id).await
    }

    async fn put_session_source(
        &self,
        session_id: &SessionId,
        source: SessionSource,
        environment: Option<Option<SessionEnvironment>>,
        expected_revision: Option<u64>,
        now_ms: i64,
    ) -> Result<SessionConfigRecord, SessionConfigError> {
        self.change_session_config(session_id, expected_revision, now_ms, |config| {
            config.source = source;
            if let Some(environment) = environment {
                config.environment = environment;
            }
        })
        .await
    }

    async fn put_session_environment(
        &self,
        session_id: &SessionId,
        environment: Option<SessionEnvironment>,
        expected_revision: Option<u64>,
        now_ms: i64,
    ) -> Result<SessionConfigRecord, SessionConfigError> {
        self.change_session_config(session_id, expected_revision, now_ms, |config| {
            config.environment = environment;
        })
        .await
    }

    async fn wanted_revisions(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<WantedRevisions>, SessionConfigError> {
        let row = sqlx::query(
            "SELECT s.revision, s.profile_id,
                    COALESCE(s.profile_revision, p.current_revision) AS profile_revision
             FROM session_configs s
             LEFT JOIN agent_profiles p
               ON p.universe_id = s.universe_id AND p.profile_id = s.profile_id
             WHERE s.universe_id = $1 AND s.session_id = $2",
        )
        .bind(self.config.universe_id)
        .bind(session_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| sql_error("read wanted revisions", error))?;
        row.map(|row| {
            Ok(WantedRevisions {
                config_revision: revision(&row, "revision")?.unwrap_or_default(),
                profile_id: profile_id(&row, "profile_id")?,
                profile_revision: revision(&row, "profile_revision")?,
            })
        })
        .transpose()
    }

    async fn count_followers(
        &self,
        profile_id: &ProfileId,
    ) -> Result<ProfileFollowers, SessionConfigError> {
        let (sessions, on_profile_machine): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(*) FILTER (WHERE st.environment_id IS NULL)
             FROM session_configs st
             JOIN sessions s ON s.universe_id = st.universe_id AND s.session_id = st.session_id
             WHERE st.universe_id = $1 AND st.profile_id = $2 AND st.profile_revision IS NULL
               AND s.deleted_at_ms IS NULL AND s.lifecycle_status <> 'closed'",
        )
        .bind(self.config.universe_id)
        .bind(profile_id.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|error| sql_error("count followers", error))?;
        Ok(ProfileFollowers {
            sessions: i64_to_u64(sessions, "followers").map_err(store_error)?,
            on_profile_machine: i64_to_u64(on_profile_machine, "followers").map_err(store_error)?,
        })
    }
}

impl PgStore {
    /// The one way that an existing configuration is written. The row of the session is locked, so
    /// that writers take turns, and its revision goes up, because lists and views of the
    /// session show the configuration.
    async fn change_session_config(
        &self,
        session_id: &SessionId,
        expected_revision: Option<u64>,
        now_ms: i64,
        change: impl FnOnce(&mut SessionConfigRecord) + Send,
    ) -> Result<SessionConfigRecord, SessionConfigError> {
        let universe_id = self.config.universe_id;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| sql_error("begin session config", error))?;
        let mut session =
            lock_session_catalog(&mut tx, universe_id, session_id, "lock session for config")
                .await
                .map_err(|error| match error {
                    SessionStoreError::SessionNotFound { session_id } => {
                        SessionConfigError::NotFound { session_id }
                    }
                    error => store_error(error),
                })?;
        let current = read_config(&mut *tx, universe_id, session_id)
            .await?
            .ok_or_else(|| SessionConfigError::NotFound {
                session_id: session_id.clone(),
            })?;
        if session.lifecycle_status == SessionLifecycleStatus::Closed {
            return Err(SessionConfigError::Closed {
                session_id: session_id.clone(),
            });
        }
        if let Some(expected) = expected_revision
            && expected != current.revision
        {
            return Err(SessionConfigError::RevisionConflict {
                session_id: session_id.clone(),
                expected,
                actual: current.revision,
            });
        }
        let mut changed = current.clone();
        change(&mut changed);
        if changed == current {
            return Ok(current);
        }
        changed.revision += 1;
        changed.updated_at_ms = now_ms;
        let columns = ConfigColumns::new(&changed.source, changed.environment.as_ref())
            .map_err(store_error)?;
        sqlx::query(
            "UPDATE session_configs
             SET profile_id = $3, profile_revision = $4, config_json = $5, environment_id = $6,
                 directory = $7, revision = revision + 1, updated_at_ms = $8
             WHERE universe_id = $1 AND session_id = $2",
        )
        .bind(universe_id)
        .bind(session_id.as_str())
        .bind(columns.profile_id)
        .bind(columns.profile_revision)
        .bind(columns.config_json)
        .bind(columns.environment_id)
        .bind(columns.directory)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|error| sql_error("write session config", error))?;
        sqlx::query(
            "UPDATE sessions SET revision = revision + 1 WHERE universe_id = $1 AND session_id = $2",
        )
        .bind(universe_id)
        .bind(session_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|error| sql_error("bump session revision", error))?;
        tx.commit()
            .await
            .map_err(|error| sql_error("commit session config", error))?;
        session.revision += 1;
        self.publish_session(&session, None);
        Ok(changed)
    }
}

pub(crate) async fn insert_config(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    session_id: &SessionId,
    config: &NewSessionConfig,
    created_at_ms: i64,
) -> Result<(), SessionStoreError> {
    let columns = ConfigColumns::new(&config.source, config.environment.as_ref())
        .map_err(|message| SessionStoreError::Store { message })?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO session_configs (universe_id, session_id, {CONFIG_COLUMNS})
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 1, $11)"
    )))
    .bind(universe_id)
    .bind(session_id.as_str())
    .bind(columns.profile_id)
    .bind(columns.profile_revision)
    .bind(columns.config_json)
    .bind(columns.environment_id)
    .bind(columns.directory)
    .bind(&config.model.provider_id)
    .bind(&config.model.api_kind)
    .bind(&config.model.model)
    .bind(created_at_ms)
    .execute(&mut **tx)
    .await
    .map_err(|error| session_sql_error("create session config", error))?;
    Ok(())
}

/// A fork or a clone starts with the configuration of its source. The revision is copied too,
/// because the configuration in a fork's log names it.
pub(crate) async fn copy_config(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    source: &SessionId,
    copy: &SessionId,
) -> Result<(), SessionStoreError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO session_configs (universe_id, session_id, {CONFIG_COLUMNS})
         SELECT universe_id, $3, {CONFIG_COLUMNS} FROM session_configs
         WHERE universe_id = $1 AND session_id = $2"
    )))
    .bind(universe_id)
    .bind(source.as_str())
    .bind(copy.as_str())
    .execute(&mut **tx)
    .await
    .map_err(|error| session_sql_error("copy session config", error))?;
    Ok(())
}

/// What a row with `PROFILE_COLUMNS` says about the session's profile.
pub(crate) fn listed_profile(row: &PgRow) -> Result<Option<SessionProfile>, SessionStoreError> {
    let read = || -> Result<Option<SessionProfile>, SessionConfigError> {
        let revision = revision(row, "config_profile_revision")?;
        Ok(
            profile_id(row, "config_profile_id")?.map(|profile_id| SessionProfile {
                profile_id,
                revision,
                follow: revision.is_none(),
            }),
        )
    };
    read().map_err(|error| SessionStoreError::Store {
        message: error.to_string(),
    })
}

struct ConfigColumns<'a> {
    profile_id: Option<&'a str>,
    profile_revision: Option<i64>,
    config_json: Option<serde_json::Value>,
    environment_id: Option<&'a str>,
    directory: Option<&'a str>,
}

impl<'a> ConfigColumns<'a> {
    fn new(
        source: &'a SessionSource,
        environment: Option<&'a SessionEnvironment>,
    ) -> Result<Self, String> {
        let (profile_id, profile_revision, config_json) = match source {
            SessionSource::Profile {
                profile_id,
                revision,
            } => {
                let revision = revision
                    .map(i64::try_from)
                    .transpose()
                    .map_err(|_| "profile revision is too large".to_owned())?;
                (Some(profile_id.as_str()), revision, None)
            }
            SessionSource::Config { config } => {
                let config = serde_json::to_value(config)
                    .map_err(|error| format!("serialize config: {error}"))?;
                (None, None, Some(config))
            }
        };
        Ok(Self {
            profile_id,
            profile_revision,
            config_json,
            environment_id: environment
                .and_then(|environment| environment.environment_id.as_deref()),
            directory: environment.and_then(|environment| environment.directory.as_deref()),
        })
    }
}

async fn read_config(
    executor: impl sqlx::PgExecutor<'_>,
    universe_id: Uuid,
    session_id: &SessionId,
) -> Result<Option<SessionConfigRecord>, SessionConfigError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {CONFIG_COLUMNS} FROM session_configs WHERE universe_id = $1 AND session_id = $2"
    )))
    .bind(universe_id)
    .bind(session_id.as_str())
    .fetch_optional(executor)
    .await
    .map_err(|error| sql_error("read session config", error))?
    .map(|row| config_from_row(&row))
    .transpose()
}

fn config_from_row(row: &PgRow) -> Result<SessionConfigRecord, SessionConfigError> {
    let source = match profile_id(row, "profile_id")? {
        Some(profile_id) => SessionSource::Profile {
            profile_id,
            revision: revision(row, "profile_revision")?,
        },
        None => SessionSource::Config {
            config: serde_json::from_value(column(row, "config_json")?)
                .map_err(|error| store_error(format!("decode config: {error}")))?,
        },
    };
    let environment = SessionEnvironment {
        environment_id: column(row, "environment_id")?,
        directory: column(row, "directory")?,
    };
    Ok(SessionConfigRecord {
        source,
        environment: (environment != SessionEnvironment::default()).then_some(environment),
        model: ModelConfig {
            provider_id: column(row, "model_provider_id")?,
            api_kind: column(row, "model_api_kind")?,
            model: column(row, "model")?,
        },
        revision: revision(row, "revision")?.unwrap_or_default(),
        updated_at_ms: column(row, "updated_at_ms")?,
    })
}

fn profile_id(row: &PgRow, name: &str) -> Result<Option<ProfileId>, SessionConfigError> {
    column::<Option<String>>(row, name)?
        .map(ProfileId::try_new)
        .transpose()
        .map_err(store_error)
}

fn revision(row: &PgRow, name: &str) -> Result<Option<u64>, SessionConfigError> {
    column::<Option<i64>>(row, name)?
        .map(|value| i64_to_u64(value, name))
        .transpose()
        .map_err(store_error)
}

fn column<'r, T: sqlx::Decode<'r, Postgres> + sqlx::Type<Postgres>>(
    row: &'r PgRow,
    name: &str,
) -> Result<T, SessionConfigError> {
    row.try_get(name)
        .map_err(|error| sql_error("decode session config", error))
}

fn sql_error(action: &str, error: sqlx::Error) -> SessionConfigError {
    store_error(format!("{action}: {error}"))
}

fn store_error(error: impl std::fmt::Display) -> SessionConfigError {
    SessionConfigError::Store {
        message: error.to_string(),
    }
}
