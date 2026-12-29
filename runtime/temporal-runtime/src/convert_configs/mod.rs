//! Converts stored profiles and sessions to the structure of `AgentConfig`. `migrate` does it
//! once, because the runtime can't read the old structure. After that, there is nothing to do.
//!
//! Once every deployment is converted, delete this folder, its line in `lib.rs`, and the two
//! calls in `main.rs`.

mod documents;
mod sessions;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, sync::Arc};

use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use store_pg::PgStore;
use uuid::Uuid;

use crate::config::DeploymentStores;
use documents::{Notes, OldInstructions, convert_profile, old_instructions};
use sessions::{convert_session, read_instructions};

/// Marks what can't be converted: in the metadata of a session, and in the document of a
/// profile. Its value is the reason.
const FAILED_KEY: &str = "conversionFailed";

/// What still has the old structure and was not given up.
const OLD_SESSIONS: &str = "FROM sessions s
    WHERE s.engine = 'core' AND s.deleted_at_ms IS NULL AND s.head_seq IS NOT NULL
      AND NOT s.metadata_json ? 'conversionFailed'
      AND NOT EXISTS (
          SELECT 1 FROM session_configs c
          WHERE c.universe_id = s.universe_id AND c.session_id = s.session_id)";
const OLD_PROFILES: &str = "FROM agent_profile_revisions
    WHERE (document_json ?| ARRAY['config', 'retention']
           OR jsonb_typeof(document_json -> 'instructions') = 'object'
           OR document_json -> 'environment' ? 'type')
      AND NOT document_json ? 'conversionFailed'";

/// Why something was not converted.
#[derive(Debug)]
enum Failure {
    /// It can't be converted, now or later. Everything else goes on without it.
    Unreadable(String),
    /// The database or the object store failed, so nothing is known about it. Another try may
    /// succeed.
    Stop(String),
}

impl From<String> for Failure {
    fn from(reason: String) -> Self {
        Self::Unreadable(reason)
    }
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        // Classes 22 and 23 refuse a value. A duplicate means that somebody else converts too.
        let refused = error
            .as_database_error()
            .and_then(|error| error.code())
            .is_some_and(|code| {
                (code.starts_with("22") || code.starts_with("23")) && code != "23505"
            });
        match refused {
            true => Self::Unreadable(error.to_string()),
            false => Self::Stop(error.to_string()),
        }
    }
}

/// Convert what still has the old structure. What can't be converted is marked and stays as it
/// was, and the runtime can't open it.
pub async fn run(pool: &PgPool) -> anyhow::Result<()> {
    rename_external_summaries(pool).await?;
    if old_structure(pool).await?.is_none() {
        return Ok(());
    }
    let stores = DeploymentStores::from_env().await?;
    convert(pool, |universe_id| stores.store_for(universe_id))
        .await?
        .print();
    Ok(())
}

/// Refuse to start on a database that still has the old structure, because `migrate` stopped or
/// an older runtime was still writing.
pub async fn check(pool: &PgPool) -> anyhow::Result<()> {
    match old_structure(pool).await? {
        None => Ok(()),
        Some(what) => anyhow::bail!(
            "the database has {what} that this runtime can't read yet. Stop every older runtime \
             and run `lightspeed-runtime migrate` again, which converts them"
        ),
    }
}

async fn old_structure(pool: &PgPool) -> Result<Option<&'static str>, sqlx::Error> {
    let found: (bool, bool) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 {OLD_SESSIONS}), EXISTS (SELECT 1 {OLD_PROFILES})"
    )))
    .fetch_one(pool)
    .await?;
    Ok(match found {
        (false, false) => None,
        (true, false) => Some("sessions"),
        (false, true) => Some("profiles"),
        (true, true) => Some("sessions and profiles"),
    })
}

async fn convert(
    pool: &PgPool,
    store_for: impl Fn(Uuid) -> Arc<PgStore>,
) -> anyhow::Result<Report> {
    let mut report = Report::default();
    let profiles: Vec<(Uuid, String, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT universe_id, profile_id, revision, document_json::text
         {OLD_PROFILES} ORDER BY universe_id, profile_id, revision"
    )))
    .fetch_all(pool)
    .await?;
    for (universe_id, profile_id, revision, document) in profiles {
        let document = serde_json::from_str(&document)?;
        let name = format!("{universe_id} profile {profile_id} revision {revision}");
        let store = store_for(universe_id);
        let mut tx = pool.begin().await?;
        let result = rewrite_profile(&mut tx, &store, (&profile_id, revision), &document).await;
        if let Some(reason) = finish(tx, name, result, &mut report).await? {
            sqlx::query(
                "UPDATE agent_profile_revisions
                 SET document_json = document_json || jsonb_build_object($4::text, $5::text)
                 WHERE universe_id = $1 AND profile_id = $2 AND revision = $3",
            )
            .bind(universe_id)
            .bind(&profile_id)
            .bind(revision)
            .bind(FAILED_KEY)
            .bind(reason)
            .execute(pool)
            .await?;
        }
    }

    // The source of a fork comes before the fork.
    let sessions: Vec<(Uuid, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT s.universe_id, s.session_id, s.lifecycle_status {OLD_SESSIONS}
         ORDER BY s.created_at_ms, s.source_seq NULLS FIRST, s.universe_id, s.session_id"
    )))
    .fetch_all(pool)
    .await?;
    for (universe_id, session_id, status) in sessions {
        let name = format!("{universe_id} session {session_id} ({status})");
        let store = store_for(universe_id);
        let mut tx = pool.begin().await?;
        let result = convert_session(&mut tx, store.as_ref(), universe_id, &session_id).await;
        if let Some(reason) = finish(tx, name, result, &mut report).await? {
            sqlx::query(
                "UPDATE sessions
                 SET metadata_json = metadata_json || jsonb_build_object($3::text, $4::text)
                 WHERE universe_id = $1 AND session_id = $2",
            )
            .bind(universe_id)
            .bind(&session_id)
            .bind(FAILED_KEY)
            .bind(reason)
            .execute(pool)
            .await?;
        }
    }
    Ok(report)
}

/// Write one item, or answer why it is given up.
async fn finish(
    tx: Transaction<'_, Postgres>,
    name: String,
    result: Result<Notes, Failure>,
    report: &mut Report,
) -> anyhow::Result<Option<String>> {
    match result {
        Ok(notes) => {
            tx.commit().await?;
            report.converted += 1;
            for what in notes.attention {
                report.attention.push(format!("{name}: {what}"));
            }
            if !notes.dropped.is_empty() {
                report.dropped.insert(name, notes.dropped);
            }
            Ok(None)
        }
        Err(Failure::Unreadable(reason)) => {
            tx.rollback().await?;
            report.failed.push(format!("{name}: {reason}"));
            // A value in metadata has room for 256 bytes.
            Ok(Some(reason.chars().take(120).collect()))
        }
        Err(Failure::Stop(reason)) => anyhow::bail!(
            "could not convert {name}: {reason}. Correct this and run `migrate` again, with the \
             same settings for the object store as the runtime. It goes on where it stopped"
        ),
    }
}

async fn rewrite_profile(
    tx: &mut PgConnection,
    store: &PgStore,
    (profile_id, revision): (&str, i64),
    document: &serde_json::Value,
) -> Result<Notes, Failure> {
    let mut lost = Notes::default();
    let instructions = match old_instructions(document)? {
        OldInstructions::None => None,
        OldInstructions::Text(text) => Some(text),
        OldInstructions::Blob(blob_ref) => {
            let blob_ref = harness::BlobRef::parse(blob_ref).map_err(|error| error.to_string())?;
            read_instructions(store, &blob_ref, &mut lost).await?
        }
    };
    let defaults = store
        .read_model_defaults()
        .await
        .map_err(|error| Failure::Stop(error.to_string()))?;
    let (document, mut notes) =
        convert_profile(document, instructions, defaults.agent_run.as_ref())?;
    notes.attention.extend(lost.attention);
    let document = serde_json::to_string(&document).map_err(|error| error.to_string())?;
    sqlx::query(
        "UPDATE agent_profile_revisions SET document_json = $4::jsonb
         WHERE universe_id = $1 AND profile_id = $2 AND revision = $3",
    )
    .bind(store.config().universe_id)
    .bind(profile_id)
    .bind(revision)
    .bind(document)
    .execute(tx)
    .await?;
    Ok(notes)
}

/// Only the name of a field in the summary changed for sessions of external agents.
async fn rename_external_summaries(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE session_summary ss
         SET summary_json = (ss.summary_json - 'active_environment_id')
             || jsonb_build_object('environment_id', ss.summary_json -> 'active_environment_id')
         FROM sessions s
         WHERE s.universe_id = ss.universe_id AND s.session_id = ss.session_id
           AND s.engine = 'external' AND ss.summary_json ? 'active_environment_id'",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Default)]
struct Report {
    converted: usize,
    attention: Vec<String>,
    dropped: BTreeMap<String, Vec<String>>,
    failed: Vec<String>,
}

impl Report {
    fn print(&self) {
        println!(
            "converted_profiles_and_sessions: {}, given up: {}",
            self.converted,
            self.failed.len()
        );
        if !self.attention.is_empty() {
            println!("\nATTENTION:");
            for what in &self.attention {
                println!("  {what}");
            }
        }
        if !self.dropped.is_empty() {
            println!("\nWithout a place in the new structure, and dropped:");
            for (name, dropped) in &self.dropped {
                println!("  {name}");
                for what in dropped {
                    println!("    - {what}");
                }
            }
        }
        if !self.failed.is_empty() {
            println!("\nGIVEN UP, left as they were. The runtime can't open them:");
            for failure in &self.failed {
                println!("  {failure}");
            }
        }
    }
}
