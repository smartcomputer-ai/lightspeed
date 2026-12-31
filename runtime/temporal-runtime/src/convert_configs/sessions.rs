//! One session: its log, its row in `session_configs`, and its summary.

use api::{AgentConfig, ModelConfig, SessionEnvironment};
use harness::{
    BlobRef, ConfigOrigin, CoreAgentCodec, CoreAgentState, SessionConfig, apply_event,
    session::StoredSessionEntry,
    storage::{BlobStore, BlobStoreError},
};
use serde_json::{Value, json};
use sqlx::PgConnection;
use temporal_workflow::CONFIG_INSTRUCTIONS_CONTEXT_KEY;
use uuid::Uuid;

use super::Failure;
use super::documents::{Notes, User, convert_config, from_log};
use crate::gateway::service::api_config::session_config_from_api;

/// An event of the log that a session sees. A fork begins with events of its source.
pub(super) struct LoggedEvent {
    pub own: bool,
    pub entry: Value,
    pub changed: bool,
}

#[derive(Debug)]
pub(super) struct ConvertedLog {
    pub config: AgentConfig,
    pub environment: Option<SessionEnvironment>,
    pub model: ModelConfig,
    /// Of the row. It is above that of the last configuration only if the session needs
    /// another one. The next run makes it then.
    pub revision: u64,
    pub active_config: SessionConfig,
    pub instructions: Option<BlobRef>,
    pub notes: Notes,
}

pub(super) async fn convert_session(
    tx: &mut PgConnection,
    blobs: &dyn BlobStore,
    universe_id: Uuid,
    session_id: &str,
) -> Result<Notes, Failure> {
    let mut log = read_log(tx, universe_id, session_id).await?;
    let mut converted = convert_log(&mut log)?;
    if let Some(blob_ref) = &converted.instructions {
        converted.config.instructions =
            read_instructions(blobs, blob_ref, &mut converted.notes).await?;
        if converted.config.instructions.is_none() {
            // The context still names the text. The next run takes that away.
            converted.revision += 1;
        }
    }
    ::profiles::validate_config(&converted.config).map_err(|error| error.to_string())?;
    write(tx, universe_id, session_id, &log, &converted).await?;
    Ok(converted.notes)
}

/// Instructions whose text is gone are left out, because nobody can bring them back. If the
/// store can't be reached, it is an error.
pub(super) async fn read_instructions(
    blobs: &dyn BlobStore,
    blob_ref: &BlobRef,
    notes: &mut Notes,
) -> Result<Option<String>, Failure> {
    match blobs.read_text(blob_ref).await {
        Ok(text) => Ok(Some(text).filter(|text| !text.trim().is_empty())),
        Err(BlobStoreError::NotFound { .. }) => {
            notes.attention.push(format!(
                "it has no instructions any more, because their text ({blob_ref}) is gone"
            ));
            Ok(None)
        }
        Err(error) => Err(Failure::Stop(format!("read the instructions: {error}"))),
    }
}

/// Rewrite the configurations in `log`, load it as the runtime does, and take from it what
/// was chosen for the session.
pub(super) fn convert_log(log: &mut [LoggedEvent]) -> Result<ConvertedLog, String> {
    let positions: Vec<usize> = (0..log.len())
        .filter(|index| configuration(&log[*index].entry).is_some())
        .collect();
    let mut active = None;
    let mut last = None;
    let mut next_event = 0;
    for (index, position) in positions.iter().enumerate() {
        // The machine is part of a configuration now. The one that was active last while
        // this configuration held goes into it.
        let end = positions.get(index + 1).copied().unwrap_or(log.len());
        for event in &log[next_event..end] {
            match active_machine(&event.entry) {
                Some(Value::Null) => active = None,
                Some(id) => active = id.as_str().map(str::to_owned),
                None => {}
            }
        }
        next_event = end;
        let event = &mut log[*position];
        let own = event.own;
        let Some(recorded) = configuration_mut(&mut event.entry) else {
            continue;
        };
        if recorded.get("origin").is_some() {
            last = None;
            continue;
        }
        if !own {
            return Err("the session that it was forked from is not converted".to_owned());
        }
        let user = User::Session {
            active: active.as_deref(),
        };
        let converted = convert_config(from_log(recorded["config"].take())?, user, None)?;
        // Earlier ones are history. Only the last one has to follow today's rules.
        let active_config = if index + 1 == positions.len() {
            configuration_of(&converted.config, converted.environment.as_ref())?
        } else {
            translate(&converted.config, converted.environment.as_ref())?
        };
        recorded["config"] = to_value(&active_config)?;
        recorded["origin"] = to_value(&ConfigOrigin {
            config_revision: index as u64 + 1,
            ..Default::default()
        })?;
        event.changed = true;
        last = Some(converted);
    }

    let state = load(log)?;
    let active_config = state
        .lifecycle
        .config
        .clone()
        .ok_or("the log has no configuration")?;
    let applied = state
        .lifecycle
        .origin
        .as_ref()
        .map_or(0, |origin| origin.config_revision);
    let (config, environment, notes) = match last {
        Some(converted) => (converted.config, converted.environment, converted.notes),
        // A fork that never changed the configuration of its source. Its source may have
        // moved to another machine since.
        None => {
            let (config, mut environment) = config_of(&active_config);
            if let (Some(machine), Some(active)) = (&mut environment, active)
                && machine.environment_id.as_ref() != Some(&active)
            {
                *machine = SessionEnvironment {
                    environment_id: Some(active),
                    directory: None,
                };
            }
            (config, environment, Notes::default())
        }
    };
    let up_to_date = configuration_of(&config, environment.as_ref())? == active_config;
    let instructions = state.context.entries.iter().find_map(|entry| {
        let key = entry.key.as_ref()?;
        (key.as_str() == CONFIG_INSTRUCTIONS_CONTEXT_KEY).then(|| entry.content.content_ref.clone())
    });
    let model = state_model(&active_config);
    Ok(ConvertedLog {
        config,
        environment,
        model,
        revision: if up_to_date { applied } else { applied + 1 }.max(1),
        active_config,
        instructions,
        notes,
    })
}

fn load(log: &[LoggedEvent]) -> Result<CoreAgentState, String> {
    let mut state = CoreAgentState::new();
    for event in log {
        let entry: StoredSessionEntry =
            serde_json::from_value(event.entry.clone()).map_err(|error| error.to_string())?;
        let at = |error: String| {
            format!(
                "event {} ({}): {error}",
                entry.position.seq, entry.event.kind
            )
        };
        let decoded = CoreAgentCodec
            .decode_entry(&entry)
            .map_err(|error| at(error.to_string()))?;
        apply_event(&mut state, &decoded).map_err(|error| at(error.to_string()))?;
    }
    Ok(state)
}

/// The same way that the runtime makes a configuration from the row of a session, so that
/// both are equal and nothing changes in the next run.
fn configuration_of(
    config: &AgentConfig,
    environment: Option<&SessionEnvironment>,
) -> Result<SessionConfig, String> {
    let model = config
        .model
        .as_ref()
        .ok_or("the configuration names no model")?
        .route();
    let resolved = ::profiles::resolve_config(config, None, environment, &model)
        .map_err(|error| error.to_string())?;
    let active_config = session_config_from_api(resolved.config).map_err(|error| error.message)?;
    active_config
        .validate()
        .map_err(|error| error.to_string())?;
    Ok(active_config)
}

/// The same without any rule.
fn translate(
    config: &AgentConfig,
    environment: Option<&SessionEnvironment>,
) -> Result<SessionConfig, String> {
    let AgentConfig {
        instructions: _,
        model,
        environment_use,
        workspaces,
        mcp_servers,
        agents,
        universe,
        models,
        tools,
    } = config.clone();
    let mut model = model.ok_or("the configuration names no model")?;
    // These two have rules of their own on the way.
    let effort = model.options.reasoning_effort.take();
    let tier = model.options.processing_tier.take();
    let mut active_config = session_config_from_api(api::ActiveConfig {
        model,
        environment: environment.cloned(),
        environment_use,
        workspaces,
        mcp_servers,
        agents,
        universe,
        models,
        tools,
    })
    .map_err(|error| error.message)?;
    active_config.options.reasoning_effort = effort;
    active_config.options.processing_tier = tier.map(|tier| match tier {
        api::ModelProcessingTier::Standard => harness::ModelProcessingTier::Standard,
        api::ModelProcessingTier::Fast => harness::ModelProcessingTier::Fast,
        api::ModelProcessingTier::Flex => harness::ModelProcessingTier::Flex,
    });
    Ok(active_config)
}

fn config_of(active_config: &SessionConfig) -> (AgentConfig, Option<SessionEnvironment>) {
    let api::ActiveConfig {
        model,
        environment,
        environment_use,
        workspaces,
        mcp_servers,
        agents,
        universe,
        models,
        tools,
    } = api_projection::active_config_to_api(active_config);
    let config = AgentConfig {
        instructions: None,
        model: Some(model),
        environment_use,
        workspaces,
        mcp_servers,
        agents,
        universe,
        models,
        tools,
    };
    (config, environment)
}

fn state_model(config: &SessionConfig) -> ModelConfig {
    api_projection::active_config_to_api(config).model.route()
}

const LIFECYCLE: &str = "/event/payload/lifecycle";

fn configuration(entry: &Value) -> Option<&Value> {
    let lifecycle = entry.pointer(LIFECYCLE)?;
    lifecycle
        .get("opened")
        .or_else(|| lifecycle.get("config_changed"))
}

fn configuration_mut(entry: &mut Value) -> Option<&mut Value> {
    let lifecycle = entry.pointer_mut(LIFECYCLE)?.as_object_mut()?;
    let name = ["opened", "config_changed"]
        .into_iter()
        .find(|name| lifecycle.contains_key(*name))?;
    lifecycle.get_mut(name)
}

/// The machine that an event made active, null if it made none active.
fn active_machine(entry: &Value) -> Option<&Value> {
    match entry.pointer("/event/payload/environment")? {
        Value::String(_) => Some(&Value::Null),
        event => event.pointer("/active_environment_set/environment_id"),
    }
}

fn to_value(value: &impl serde::Serialize) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| error.to_string())
}

async fn read_log(
    tx: &mut PgConnection,
    universe_id: Uuid,
    session_id: &str,
) -> Result<Vec<LoggedEvent>, Failure> {
    let rows: Vec<(bool, String)> = sqlx::query_as(
        "WITH RECURSIVE lineage AS (
            SELECT session_id, source_session_id, source_seq, head_seq AS through_seq
            FROM sessions WHERE universe_id = $1 AND session_id = $2
            UNION ALL
            SELECT s.session_id, s.source_session_id, s.source_seq,
                   LEAST(l.through_seq, l.source_seq)
            FROM lineage l JOIN sessions s
              ON s.universe_id = $1 AND s.session_id = l.source_session_id
            WHERE l.source_seq IS NOT NULL
        )
        SELECT e.session_id = $2, e.entry_json::text
        FROM lineage l JOIN session_events e
          ON e.universe_id = $1 AND e.session_id = l.session_id AND e.seq <= l.through_seq
         AND e.seq > COALESCE(l.source_seq, 0)
        ORDER BY e.seq",
    )
    .bind(universe_id)
    .bind(session_id)
    .fetch_all(tx)
    .await?;
    rows.into_iter()
        .map(|(own, entry)| {
            Ok(LoggedEvent {
                own,
                entry: serde_json::from_str(&entry).map_err(|error| error.to_string())?,
                changed: false,
            })
        })
        .collect()
}

async fn write(
    tx: &mut PgConnection,
    universe_id: Uuid,
    session_id: &str,
    log: &[LoggedEvent],
    converted: &ConvertedLog,
) -> Result<(), Failure> {
    for event in log.iter().filter(|event| event.changed) {
        let updated = sqlx::query(
            "UPDATE session_events
             SET entry_json = jsonb_set(entry_json, '{event,payload}', $4::jsonb)
             WHERE universe_id = $1 AND session_id = $2 AND seq = $3",
        )
        .bind(universe_id)
        .bind(session_id)
        .bind(event.entry["position"]["seq"].as_i64())
        .bind(event.entry["event"]["payload"].to_string())
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(Failure::Stop("an event is gone".to_owned()));
        }
    }
    let environment = converted.environment.as_ref();
    sqlx::query(
        "INSERT INTO session_configs (universe_id, session_id, config_json, environment_id,
             directory, model_provider_id, model_api_kind, model, revision, updated_at_ms)
         SELECT $1, $2, $3::jsonb, $4, $5, $6, $7, $8, $9, updated_at_ms
         FROM sessions WHERE universe_id = $1 AND session_id = $2",
    )
    .bind(universe_id)
    .bind(session_id)
    .bind(to_value(&converted.config)?.to_string())
    .bind(environment.and_then(|environment| environment.environment_id.as_deref()))
    .bind(environment.and_then(|environment| environment.directory.as_deref()))
    .bind(&converted.model.provider_id)
    .bind(&converted.model.api_kind)
    .bind(&converted.model.model)
    .bind(converted.revision as i64)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM session_checkpoints WHERE universe_id = $1 AND session_id = $2")
        .bind(universe_id)
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE session_summary
         SET summary_json = (summary_json - 'active_environment_id') || $3::jsonb
         WHERE universe_id = $1 AND session_id = $2",
    )
    .bind(universe_id)
    .bind(session_id)
    .bind(summary_of(&converted.active_config).to_string())
    .execute(&mut *tx)
    .await?;
    // Lists of sessions are kept by revision.
    sqlx::query(
        "UPDATE sessions SET revision = revision + 1
         WHERE universe_id = $1 AND session_id = $2",
    )
    .bind(universe_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// What `harness::storage::summary` takes from a configuration.
fn summary_of(config: &SessionConfig) -> Value {
    let machine = config
        .environment
        .as_ref()
        .map(|environment| &environment.environment_id);
    let sorted = |mut ids: Vec<&String>| {
        ids.sort();
        ids.dedup();
        json!(ids)
    };
    json!({
        "environment_id": machine,
        "attachments": {
            "workspaces": sorted(
                config
                    .workspaces
                    .iter()
                    .flat_map(|workspaces| &workspaces.attached)
                    .map(|attachment| &attachment.workspace_id)
                    .collect(),
            ),
            "environments": sorted(machine.into_iter().collect()),
            "mcp_servers": sorted(config.mcp_servers.iter().collect()),
        },
    })
}
