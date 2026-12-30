use api::ModelConfig;
use serde_json::{Value, json};

use std::{str::FromStr as _, sync::Arc};

use harness::storage::BlobStore as _;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use store_pg::{PgStore, PgStoreConfig};
use uuid::Uuid;

use super::documents::{
    OldInstructions, User, convert_config, convert_profile, from_log, old_instructions,
};
use super::sessions::{LoggedEvent, convert_log};

fn convert(document: Value) -> (Value, Vec<String>, Vec<String>) {
    let instructions = match old_instructions(&document).unwrap() {
        OldInstructions::Text(text) => Some(text),
        _ => None,
    };
    let (document, notes) = convert_profile(&document, instructions, None).unwrap();
    (
        serde_json::to_value(document).unwrap(),
        notes.dropped,
        notes.attention,
    )
}

/// A profile as the API returned it, with everything that a profile on a machine could have.
fn on_a_machine() -> Value {
    json!({
        "instructions": {"type": "text", "text": "Review the release."},
        "metadata": {"team": "docs"},
        "retention": {"deleteAfterCloseMs": 86400000},
        "config": {
            "model": {"providerId": "openai", "apiKind": "openai:responses", "model": "gpt-6.2-sol"},
            "generation": {"reasoningEffort": "high", "maxOutputTokens": 4096, "parallelToolUse": true,
                           "processingTier": "fast", "toolChoice": {"type": "requiredAny"}},
            "limits": {"maxTurns": 40},
            "context": {"inputLimitTokens": 200000,
                        "compaction": {"mode": "providerStandalone", "compactThresholdTokens": 150000}},
            "features": {
                "vfs": {"version": 1, "workspaces": [
                    {"path": "/wiki", "workspaceId": "wiki", "access": "read"}]},
                "web": {"version": 1, "fetch": {}, "search": {"allowedDomains": ["example.com"]}},
                "subagents": {"version": 1, "agents": [{"profileId": "tester"}], "allowEnvironmentAgents": true,
                              "maxDepth": 2, "maxConcurrent": 3, "runTimeoutMs": 60000},
                "codeMode": {"version": 1, "allowedTools": ["env.read_file"], "timeoutMs": 120000,
                             "maxMemoryBytes": 67108864, "maxStackBytes": 1048576, "maxSourceBytes": 262144,
                             "maxCatalogBytes": 1048576, "maxRequestBytes": 1048576, "maxResultBytes": 2097152,
                             "maxOutputBytes": 1048576, "maxToolCalls": 128, "maxOutstandingToolCalls": 16},
                "timers": {"version": 1},
                "environments": {"version": 1, "selection": true,
                    "prompts": {}, "skills": {"roots": ["team/skills"]},
                    "environments": [
                        {"environmentId": "old-box", "access": "read"},
                        {"environmentId": "build-box", "default": true, "access": "exec", "workingDirectory": "/srv/app"}]},
                "mcp": {"version": 1,
                    "servers": [{"serverId": "linear"}, {"serverId": "notion", "tools": ["search"]}],
                    "environment": {"exposure": "inject", "approval": "always", "servers": ["browser"]}}
            }
        }
    })
}

#[test]
fn a_profile_keeps_everything_that_has_a_place() {
    let (document, dropped, attention) = convert(on_a_machine());
    assert_eq!(
        document,
        json!({
            "instructions": "Review the release.",
            "model": {"providerId": "openai", "apiKind": "openai:responses", "model": "gpt-6.2-sol",
                "options": {"reasoningEffort": "high", "maxOutputTokens": 4096, "parallelToolUse": true,
                    "processingTier": "fast", "inputLimitTokens": 200000,
                    "compaction": {"mode": "providerStandalone", "compactThresholdTokens": 150000}}},
            "environmentUse": {"access": "exec", "instructions": true, "skills": true,
                               "mcpServers": true},
            "environment": {"environmentId": "build-box", "directory": "/srv/app"},
            "mcpServers": ["linear", "notion"],
            "agents": {"profiles": ["tester"], "installed": "all", "maxConcurrent": 3, "runTimeoutMs": 60000},
            "tools": {"webFetch": true, "webSearch": {"allowedDomains": ["example.com"]}, "timers": true,
                      "codeMode": {"timeoutMs": 120000}},
            "metadata": {"team": "docs"},
            "lifecycle": {"deleteAfterCloseMs": 86400000}
        })
    );
    assert_eq!(attention.len(), 1);
    assert!(attention[0].contains("approval"));
    let all = dropped.join("\n");
    for what in [
        "toolChoice",
        "machine old-box",
        "by the agent itself",
        "workspace wiki",
        "team/skills",
        "notion (search)",
        "env.read_file",
        "maxResultBytes 2097152",
        "browser",
        "listing all tools",
        "maxTurns 40",
    ] {
        assert!(all.contains(what), "{what} is not listed in\n{all}");
    }
    assert_eq!(dropped.len(), 11, "{all}");
}

#[test]
fn attached_workspaces_stay_without_a_machine() {
    let (document, dropped, _) = convert(json!({"config": {"features": {"vfs": {
        "version": 1, "workingDirectory": "/wiki",
        "workspaces": [
            {"path": "/wiki", "workspaceId": "wiki", "access": "edit"},
            {"path": "/seed", "snapshotRef": "sha256:00", "access": "read"}],
        "prompts": {}, "skills": {}
    }}}}));
    assert_eq!(
        document,
        json!({"workspaces": {"instructions": true, "skills": true,
            "attached": [{"path": "/wiki", "workspaceId": "wiki", "access": "edit"}]}})
    );
    assert_eq!(dropped.len(), 2, "{dropped:?}");
}

#[test]
fn a_profile_that_inherits_the_machine_of_its_parent_names_none() {
    let (document, dropped, _) = convert(json!({"config": {"features": {"environments": {
        "version": 1, "selection": false, "prompts": {}, "environments": [{"inherit": true, "access": "edit"}]
    }}}}));
    assert_eq!(
        document,
        json!({"environmentUse": {"access": "edit", "instructions": true}})
    );
    assert!(dropped.is_empty(), "{dropped:?}");

    let (document, dropped, _) = convert(json!({"config": {"features": {"environments": {
        "environments": [{"inherit": true, "access": "edit", "workingDirectory": "docs"}]
    }}}}));
    assert_eq!(document, json!({"environmentUse": {"access": "edit"}}));
    assert_eq!(dropped.len(), 1);
    assert!(dropped[0].contains("docs"));
}

/// Every setting that the runtime once had and that later versions ignored.
#[test]
fn settings_of_earlier_versions_are_listed() {
    let config = from_log(json!({
        "model": {"provider_id": "openai", "api_kind": "open_ai_responses", "model": "m"},
        "limits": {"max_tool_rounds": 50, "max_turns": 0},
        "context": {"reported_input_limit_tokens": 100000},
        "features": {
            "vfs": {"version": 1, "tools": "edit", "workspace_links": [
                {"path": "/wiki", "access": "read_write", "target": {"type": "workspace", "workspace_id": "wiki"}}]},
            "subagents": {"agents": [{"profile_id": "tester"}], "deadline_ms": 600000, "max_descendants": 16},
            "environments": {"version": 1, "commands": true, "jobs": false, "tools": "edit",
                             "working_directory": "/srv", "providers": ["incus"], "registration_keys": ["key"],
                             "selection_tools": true,
                             "skills": {"project_root": "/srv", "additional_roots": ["/skills"], "working_directory": "/srv"}},
            "mcp": {"servers": [{"server_id": "linear", "allowed_tools": ["search"], "approval": "always",
                                 "defer_loading": true}]},
            "fleet": {"version": 1, "spawn": {"bases": ["self"]}}
        }
    }))
    .unwrap();
    let converted = convert_config(config, User::Session { active: None }, None).unwrap();
    assert_eq!(converted.config.mcp_servers, ["linear"]);
    let dropped = converted.notes.dropped;
    for what in [
        "config.limits.maxToolRounds 50",
        "reportedInputLimitTokens",
        "vfs.tools",
        "vfs.workspaceLinks",
        "deadlineMs",
        "maxDescendants",
        "environments.commands",
        "environments.tools",
        "environments.workingDirectory",
        "providers",
        "registrationKeys",
        "selectionTools",
        "skills.projectRoot",
        "skills.additionalRoots",
        "skills.workingDirectory",
        "allowedTools",
        "servers.approval",
        "deferLoading",
        "features.fleet",
    ] {
        assert!(
            dropped.iter().any(|line| line.contains(what)),
            "{what} is not listed in {dropped:#?}"
        );
    }
    assert_eq!(dropped.len(), 19, "{dropped:#?}");
}

#[test]
fn options_need_a_model() {
    let document = json!({"config": {"generation": {"reasoningEffort": "low"}}});
    let (without, dropped, _) = convert(document.clone());
    assert_eq!((without, dropped.len()), (json!({}), 1));

    let default = ModelConfig {
        provider_id: "openai".to_owned(),
        api_kind: "openai:responses".to_owned(),
        model: "default".to_owned(),
    };
    let (document, notes) = convert_profile(&document, None, Some(&default)).unwrap();
    let model = document.config.model.unwrap();
    assert_eq!(model.route(), default);
    assert_eq!(model.options.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(notes.dropped.len(), 1);
}

#[test]
fn old_instructions_can_name_a_blob() {
    let blob = json!({"instructions": {"type": "textRef", "blobRef": "sha256:00"}});
    assert_eq!(
        old_instructions(&blob),
        Ok(OldInstructions::Blob("sha256:00".to_owned()))
    );
}

fn logged_config() -> Value {
    json!({
        "model": {"provider_id": "anthropic", "api_kind": "anthropic_messages", "model": "claude"},
        "generation": {"reasoning_effort": "high", "tool_choice": {"specific": {"tool_id": "read_file"}}},
        "context": {"compaction": {"mode": "provider_triggered", "compact_threshold_tokens": 60000}},
        "features": {
            "code_mode": {"version": 1, "timeout_ms": 60000, "max_tool_calls": 5, "max_memory_bytes": 67108864},
            "subagents": {"version": 1, "agents": [{"profile_id": "tester"}], "max_depth": 2, "max_concurrent": 8},
            "environments": {"version": 1, "selection": false, "environments": [
                {"environment_id": "a", "default": true, "access": "jobs", "working_directory": "/a"},
                {"environment_id": "b", "default": false, "access": "read", "working_directory": "/b"}]},
            "mcp": {"version": 1, "servers": [{"server_id": "linear"}],
                    "environment": {"exposure": "search", "approval": "never"}}
        }
    })
}

#[test]
fn a_session_stays_on_its_active_machine() {
    let convert = |active| {
        let config = from_log(logged_config()).unwrap();
        convert_config(config, User::Session { active }, None).unwrap()
    };
    let on_a = convert(Some("a"));
    let place = on_a.environment.unwrap();
    assert_eq!(place.environment_id.as_deref(), Some("a"));
    assert_eq!(place.directory.as_deref(), Some("/a"));
    assert!(on_a.config.environment_use.unwrap().mcp_servers);
    assert_eq!(on_a.notes.dropped, ["machine b", "toolChoice"]);
    let model = on_a.config.model.unwrap();
    assert_eq!(model.api_kind, "anthropic:messages");
    assert_eq!(on_a.config.tools.code_mode.unwrap().max_tool_calls, Some(5));
    assert_eq!(on_a.config.agents.unwrap().max_depth, None);

    let on_b = convert(Some("b"));
    let place = on_b.environment.unwrap();
    assert_eq!(place.environment_id.as_deref(), Some("b"));
    assert!(!on_b.config.environment_use.unwrap().mcp_servers);

    let without = convert(None);
    let place = without.environment.unwrap();
    assert_eq!(place.environment_id.as_deref(), Some("a"));
    assert!(without.notes.dropped[0].contains("no active machine"));
}

#[test]
fn attached_workspaces_of_a_session_are_read_from_the_log() {
    let config = from_log(json!({
        "model": {"provider_id": "openai", "api_kind": "open_ai_completions", "model": "m"},
        "features": {"vfs": {"version": 1, "workspaces": [
            {"path": "/wiki", "access": "edit", "target": {"type": "workspace", "workspace_id": "wiki"}},
            {"path": "/seed", "access": "read", "target": {"type": "snapshot", "snapshot_ref": "sha256:00"}}]}}
    }))
    .unwrap();
    let converted = convert_config(config, User::Session { active: None }, None).unwrap();
    let workspaces = converted.config.workspaces.unwrap();
    assert_eq!(workspaces.attached[0].workspace_id, "wiki");
    assert_eq!(converted.notes.dropped, ["snapshot at /seed"]);
}

/// A complete log of a closed session, as the runtime wrote it before.
fn recorded_log() -> Vec<LoggedEvent> {
    let entries: Vec<Value> = serde_json::from_str(include_str!("old_session_log.json")).unwrap();
    entries
        .into_iter()
        .map(|entry| LoggedEvent {
            own: true,
            entry,
            changed: false,
        })
        .collect()
}

#[test]
fn a_recorded_log_loads_again() {
    let mut log = recorded_log();
    let converted = convert_log(&mut log).unwrap();
    assert_eq!(converted.revision, 1);
    assert_eq!(
        converted.environment.unwrap().environment_id.as_deref(),
        Some("env"),
        "it had no active machine at the end, so the default counts"
    );
    assert_eq!(
        converted.active_config.environment.unwrap().environment_id,
        "env",
        "the log says the same as the config, so the next run has nothing to change"
    );
    assert_eq!(log.iter().filter(|event| event.changed).count(), 1);
    let origin = &log[0].entry["event"]["payload"]["lifecycle"]["opened"]["origin"];
    assert_eq!(origin, &json!({"config_revision": 1}));
}

#[test]
fn only_the_last_configuration_has_to_follow_todays_rules() {
    let with_effort = |effort: &str| {
        json!({"model": {"provider_id": "openai", "api_kind": "open_ai_responses", "model": "m"},
               "generation": {"reasoning_effort": effort, "processing_tier": "flex"}})
    };
    let log = |first: &str, last: &str| -> Vec<LoggedEvent> {
        let event = |seq: u64, kind: &str, lifecycle: Value| LoggedEvent {
            own: true,
            entry: json!({"position": {"seq": seq}, "observed_at_ms": seq, "joins": {}, "event": {
                "kind": format!("lightspeed.core.lifecycle.{kind}"), "version": 1,
                "payload": {"lifecycle": {kind: lifecycle}}}}),
            changed: false,
        };
        vec![
            event(1, "opened", json!({"config": with_effort(first)})),
            event(
                2,
                "config_changed",
                json!({"config": with_effort(last), "revision": 1}),
            ),
        ]
    };
    let mut history = log("turbo", "high");
    let converted = convert_log(&mut history).unwrap();
    assert_eq!(converted.revision, 2);
    let earlier = &history[0].entry["event"]["payload"]["lifecycle"]["opened"];
    assert_eq!(
        earlier["config"]["options"],
        json!({"reasoning_effort": "turbo", "processing_tier": "flex"})
    );
    assert!(
        convert_log(&mut log("high", "turbo"))
            .unwrap_err()
            .contains("turbo")
    );
}

#[test]
fn a_fork_uses_what_its_source_was_converted_to() {
    let mut log = recorded_log();
    for event in &mut log {
        event.own = false;
    }
    assert!(convert_log(&mut log).unwrap_err().contains("forked"));

    let mut log = recorded_log();
    convert_log(&mut log).unwrap();
    for event in &mut log {
        event.own = false;
        event.changed = false;
    }
    let fork = convert_log(&mut log).unwrap();
    assert_eq!(fork.revision, 1);
    assert!(log.iter().all(|event| !event.changed));

    // The fork chose its machine, and the source went on to another one.
    let last = log.len() - 1;
    let cleared = (0..last)
        .find(|index| log[*index].entry["event"]["payload"]["environment"].is_string())
        .unwrap();
    log[cleared].entry["event"]["kind"] = json!("lightspeed.core.environment.active_set");
    log[cleared].entry["event"]["payload"]["environment"] =
        json!({"active_environment_set": {"environment_id": "env"}});
    log[0].entry["event"]["payload"]["lifecycle"]["opened"]["config"]["environment"]["environment_id"] =
        json!("elsewhere");
    let fork = convert_log(&mut log).unwrap();
    assert_eq!(
        fork.environment.unwrap().environment_id.as_deref(),
        Some("env")
    );
    assert_eq!(fork.revision, 2, "the next run moves it back");
}

/// In a schema of its own, because the command goes over the whole database.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn a_database_is_converted_once_and_the_rest_is_given_up() {
    let url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("source scripts/dev/env.sh; PostgreSQL is required");
    let admin = PgPool::connect(&url).await.unwrap();
    let schema = format!("lightspeed_convert_test_{}", Uuid::new_v4().simple());
    let statement = |sql: String| sqlx::raw_sql(sqlx::AssertSqlSafe(sql));
    statement(format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let options = PgConnectOptions::from_str(&url)
        .unwrap()
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options)
        .await
        .unwrap();
    // Dropped in any case, also if an assertion fails.
    let result = tokio::spawn({
        let pool = pool.clone();
        async move { convert_a_database(&pool).await }
    })
    .await;
    pool.close().await;
    statement(format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
    result.unwrap();
}

async fn convert_a_database(pool: &PgPool) {
    PgStore::migrate(pool).await.unwrap();
    let universe_id = Uuid::new_v4();
    let store = Arc::new(PgStore::new(pool.clone(), PgStoreConfig::new(universe_id)));
    store.ensure_universe().await.unwrap();
    super::run(pool).await.expect("nothing to do, and no store");
    super::check(pool).await.expect("a new database");

    let text = store.put_bytes(b"Review.".to_vec()).await.unwrap();
    let gone = harness::BlobRef::from_bytes(b"gone");
    let blob = |blob_ref: &harness::BlobRef| json!({"instructions": {"type": "textRef", "blobRef": blob_ref}});
    for (profile_id, document) in [
        ("broken", json!({"instructions": {"type": "strange"}})),
        ("kept", blob(&text)),
        ("lost", blob(&gone)),
        (
            "new",
            json!({"instructions": "Text.", "environment": {"environmentId": "box"}, "environmentUse": {"access": "read"}}),
        ),
        (
            "oldest",
            json!({"environment": {"type": "existing", "environmentId": "box"}}),
        ),
    ] {
        insert_profile(pool, universe_id, profile_id, &document).await;
    }
    let log = recorded_log();
    for (session_id, events) in [("good", &log[..]), ("bad", &log[1..]), ("empty", &[])] {
        sqlx::query(
            "INSERT INTO sessions (universe_id, session_id, retention_root_session_id, root_session_id, head_seq, created_at_ms, updated_at_ms)
             VALUES ($1, $2, $2, $2, $3, 1, 1)",
        )
        .bind(universe_id)
        .bind(session_id)
        .bind(events.last().map(|event| event.entry["position"]["seq"].as_i64().unwrap()))
        .execute(pool)
        .await
        .unwrap();
        for event in events {
            sqlx::query("INSERT INTO session_events (universe_id, session_id, entry_json) VALUES ($1, $2, $3::jsonb)")
                .bind(universe_id)
                .bind(session_id)
                .bind(event.entry.to_string())
                .execute(pool)
                .await
                .unwrap();
        }
    }
    let new = document(pool, "new").await;
    let refusal = super::check(pool).await.unwrap_err().to_string();
    assert!(refusal.contains("sessions and profiles") && refusal.contains("migrate"));

    let report = super::convert(pool, |_| store.clone()).await.unwrap();
    assert_eq!(report.converted, 4);
    assert_eq!(report.failed.len(), 2, "{:?}", report.failed);
    assert!(
        report
            .attention
            .iter()
            .any(|line| line.contains("profile lost"))
    );
    super::check(pool).await.expect("the runtime starts");
    assert_eq!(
        document(pool, "kept").await,
        json!({"instructions": "Review."})
    );
    assert_eq!(document(pool, "lost").await, json!({}));
    assert_eq!(document(pool, "new").await, new);
    assert!(document(pool, "broken").await["conversionFailed"].is_string());
    let reason: String = sqlx::query_scalar(
        "SELECT metadata_json ->> 'conversionFailed' FROM sessions WHERE session_id = 'bad'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!reason.is_empty());
    let again = super::convert(pool, |_| store.clone()).await.unwrap();
    assert_eq!((again.converted, again.failed.len()), (0, 0));

    // A text in an object store that this command can't reach is not a text that is gone.
    let stored = harness::BlobRef::from_bytes(b"stored elsewhere");
    sqlx::query(
        "INSERT INTO cas_blobs (universe_id, digest, byte_len, storage_kind, object_key, created_at_ms, touched_at_ms)
         VALUES ($1, substr($2, 8), 16, 'object', 'key', 1, 1)",
    )
    .bind(universe_id)
    .bind(stored.to_string())
    .execute(pool)
    .await
    .unwrap();
    insert_profile(pool, universe_id, "stored", &blob(&stored)).await;
    let stopped = super::convert(pool, |_| store.clone()).await;
    let error = stopped.err().expect("nothing is given up").to_string();
    assert!(error.contains("object store"), "{error}");
    assert_eq!(document(pool, "stored").await, blob(&stored));
    super::check(pool).await.expect_err("it is still to do");
}

async fn insert_profile(pool: &PgPool, universe_id: Uuid, profile_id: &str, document: &Value) {
    sqlx::query(
        "WITH profile AS (
            INSERT INTO agent_profiles (universe_id, profile_id, current_revision, created_at_ms, updated_at_ms)
            VALUES ($1, $2, 3, 1, 1))
         INSERT INTO agent_profile_revisions (universe_id, profile_id, revision, document_json, saved_at_ms)
         VALUES ($1, $2, 3, $3::jsonb, 1)",
    )
    .bind(universe_id)
    .bind(profile_id)
    .bind(document.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn document(pool: &PgPool, profile_id: &str) -> Value {
    let document: String = sqlx::query_scalar(
        "SELECT document_json::text FROM agent_profile_revisions WHERE profile_id = $1",
    )
    .bind(profile_id)
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&document).unwrap()
}
