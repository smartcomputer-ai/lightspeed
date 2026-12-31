//! The rules of a configuration that need no database, and what it comes to in a session.

use std::collections::BTreeSet;

use api::{
    ActiveConfig, AgentConfig, AgentModel, Agents, CodeMode, EnvironmentAccess, EnvironmentUse,
    ModelConfig, ModelOptions, Selection, SessionEnvironment, SessionProfile, Tools,
    UniverseLookup, WebSearch, WorkspaceAttachment,
};
use harness::{
    CODE_MODE_TIMEOUT_CEILING_MS, CodeModeConfig, SUBAGENT_DEFAULT_MAX_CONCURRENT,
    SUBAGENT_DEFAULT_MAX_DEPTH,
};

use crate::ProfileError;

const CODE_MODE_MAX_TOOL_CALLS: u32 = 1024;

/// What a session works with: its active configuration, and the instructions for its context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedConfig {
    pub config: ActiveConfig,
    pub instructions: Option<String>,
}

/// Fill in what a configuration leaves out.
///
/// The machine is the session's own, else the profile's. The directory is the session's own;
/// else the profile's, but only on the profile's machine. Without `environmentUse`, both stay
/// without effect. `fixed_model` is the model that the session started with: a configuration
/// without a model uses it, and one with a model has to keep its provider and API kind.
pub fn resolve_config(
    config: &AgentConfig,
    profile_environment: Option<&SessionEnvironment>,
    own: Option<&SessionEnvironment>,
    fixed_model: &ModelConfig,
) -> Result<ResolvedConfig, ProfileError> {
    let model = config
        .model
        .clone()
        .unwrap_or_else(|| AgentModel::from(fixed_model.clone()));
    if (&model.provider_id, &model.api_kind) != (&fixed_model.provider_id, &fixed_model.api_kind) {
        return Err(invalid(format!(
            "the provider and API kind of a session are fixed: it started with {} ({}), and this configuration has {} ({})",
            fixed_model.provider_id, fixed_model.api_kind, model.provider_id, model.api_kind
        )));
    }
    let config = AgentConfig {
        model: Some(model.clone()),
        ..config.clone()
    };
    validate_config(&config)?;
    Ok(ResolvedConfig {
        config: ActiveConfig {
            model,
            environment: config
                .environment_use
                .as_ref()
                .and_then(|_| resolve_environment(profile_environment, own)),
            environment_use: config.environment_use,
            workspaces: config.workspaces,
            mcp_servers: config.mcp_servers,
            agents: config.agents.map(|agents| Agents {
                max_depth: agents.max_depth.or(Some(SUBAGENT_DEFAULT_MAX_DEPTH)),
                max_concurrent: agents
                    .max_concurrent
                    .or(Some(SUBAGENT_DEFAULT_MAX_CONCURRENT)),
                ..agents
            }),
            universe: config.universe,
            models: config.models,
            tools: Tools {
                code_mode: config.tools.code_mode.map(|code_mode| {
                    let defaults = CodeModeConfig::default();
                    CodeMode {
                        timeout_ms: code_mode.timeout_ms.or(Some(defaults.timeout_ms)),
                        max_tool_calls: code_mode.max_tool_calls.or(Some(defaults.max_tool_calls)),
                    }
                }),
                ..config.tools
            },
        },
        instructions: config.instructions,
    })
}

/// Resolve the machine and directory for a configuration with `environmentUse`.
/// The profile's directory applies only on the profile's machine.
pub fn resolve_environment(
    profile: Option<&SessionEnvironment>,
    own: Option<&SessionEnvironment>,
) -> Option<SessionEnvironment> {
    let of_profile = profile.and_then(|environment| environment.environment_id.as_ref());
    let environment_id = own
        .and_then(|environment| environment.environment_id.as_ref())
        .or(of_profile)?;
    let directory = own
        .and_then(|environment| environment.directory.as_ref())
        .or_else(|| {
            profile
                .filter(|_| of_profile == Some(environment_id))
                .and_then(|environment| environment.directory.as_ref())
        });
    Some(SessionEnvironment {
        environment_id: Some(environment_id.clone()),
        directory: directory.cloned(),
    })
}

/// The rules that depend on the provider need `config.model`. Without one, `resolve_config`
/// checks them for the model that the session has.
pub fn validate_config(config: &AgentConfig) -> Result<(), ProfileError> {
    if let Some(instructions) = &config.instructions {
        validate_text("instructions", instructions)?;
    }
    if let Some(model) = &config.model {
        validate_model(model)?;
    }
    if let Some(environment_use) = &config.environment_use {
        validate_environment_use(environment_use)?;
        if config.workspaces.is_some() {
            return Err(invalid(
                "environmentUse and workspaces exclude each other: a session works on a machine \
                 or in attached workspaces. Connect the workspaces to the machine instead",
            ));
        }
    }
    if let Some(workspaces) = &config.workspaces {
        validate_attached_workspaces(&workspaces.attached)?;
    }
    validate_unique("mcpServers", config.mcp_servers.iter().map(String::as_str))?;
    if let Some(agents) = &config.agents {
        validate_agents(agents)?;
    }
    if let Some(UniverseLookup {
        environments,
        mcp_servers,
        workspaces,
    }) = &config.universe
    {
        validate_selection("universe.environments", environments)?;
        validate_selection("universe.mcpServers", mcp_servers)?;
        validate_selection("universe.workspaces", workspaces)?;
    }
    validate_selection("models", &config.models)?;
    validate_tools(&config.tools, config.model.as_ref())
}

pub fn validate_session_environment(environment: &SessionEnvironment) -> Result<(), ProfileError> {
    let SessionEnvironment {
        environment_id,
        directory,
    } = environment;
    if environment_id.is_none() && directory.is_none() {
        return Err(invalid(
            "environment needs an environmentId, a directory or both",
        ));
    }
    if let Some(environment_id) = environment_id {
        harness::EnvironmentId::try_new(environment_id.clone())
            .map_err(|error| invalid(format!("environment.environmentId: {error}")))?;
    }
    if let Some(directory) = directory {
        validate_text("environment.directory", directory)?;
        if directory.contains('\0') {
            return Err(invalid("environment.directory must not contain NUL"));
        }
    }
    Ok(())
}

/// Whether `environment` can be chosen next to `config`. A session that keeps its choice while
/// its configuration changes needs no check: without `environmentUse`, the choice has no effect.
pub fn validate_environment_choice(
    config: &AgentConfig,
    environment: &SessionEnvironment,
) -> Result<(), ProfileError> {
    validate_session_environment(environment)?;
    if config.environment_use.is_none() {
        return Err(invalid(
            "environment needs environmentUse, which says how the agent may use a machine",
        ));
    }
    Ok(())
}

pub fn validate_session_profile(profile: &SessionProfile) -> Result<(), ProfileError> {
    if profile.follow && profile.revision.is_some() {
        return Err(invalid(
            "profile.revision and profile.follow exclude each other",
        ));
    }
    validate_positive("profile.revision", profile.revision)
}

fn validate_model(model: &AgentModel) -> Result<(), ProfileError> {
    let AgentModel {
        provider_id,
        api_kind,
        model,
        options,
    } = model;
    validate_text("model.providerId", provider_id)?;
    validate_text("model.apiKind", api_kind)?;
    validate_text("model.model", model)?;
    let ModelOptions {
        reasoning_effort,
        max_output_tokens,
        processing_tier,
        parallel_tool_use: _,
        input_limit_tokens,
        // Its limits differ between the API kinds. The harness knows them.
        compaction: _,
    } = options;
    if let Some(effort) = reasoning_effort {
        validate_text("model.options.reasoningEffort", effort)?;
    }
    validate_positive(
        "model.options.maxOutputTokens",
        max_output_tokens.map(u64::from),
    )?;
    validate_positive(
        "model.options.inputLimitTokens",
        input_limit_tokens.map(u64::from),
    )?;
    if processing_tier.is_some() && !(provider_id == "openai" && api_kind.starts_with("openai:")) {
        return Err(invalid(
            "model.options.processingTier is supported only by the built-in OpenAI provider",
        ));
    }
    Ok(())
}

fn validate_environment_use(environment_use: &EnvironmentUse) -> Result<(), ProfileError> {
    if environment_use.mcp_servers && environment_use.access < EnvironmentAccess::Exec {
        return Err(invalid("environmentUse.mcpServers needs the access exec"));
    }
    Ok(())
}

fn validate_attached_workspaces(attached: &[WorkspaceAttachment]) -> Result<(), ProfileError> {
    let mut paths: Vec<&str> = Vec::with_capacity(attached.len());
    for attachment in attached {
        let path = attachment.path.as_str();
        validate_text("workspaces.attached.workspaceId", &attachment.workspace_id)?;
        let is_canonical = path == "/"
            || path.strip_prefix('/').is_some_and(|rest| {
                rest.split('/')
                    .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\0'))
            });
        if !is_canonical {
            return Err(invalid(format!(
                "workspaces.attached.path must be an absolute path without . and .. and without / at its end: {path:?}"
            )));
        }
        if let Some(other) = paths
            .iter()
            .find(|other| contains_path(other, path) || contains_path(path, other))
        {
            return Err(invalid(format!(
                "attached workspaces must not overlap: {other:?} and {path:?}"
            )));
        }
        paths.push(path);
    }
    Ok(())
}

fn contains_path(outer: &str, inner: &str) -> bool {
    outer == "/"
        || inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn validate_agents(agents: &Agents) -> Result<(), ProfileError> {
    let Agents {
        profiles,
        installed,
        reach: _,
        configure: _,
        configure_self: _,
        max_depth,
        max_concurrent,
        run_timeout_ms,
    } = agents;
    validate_selection("agents.profiles", profiles)?;
    validate_selection("agents.installed", installed)?;
    validate_positive("agents.maxDepth", max_depth.map(u64::from))?;
    validate_positive("agents.maxConcurrent", max_concurrent.map(u64::from))?;
    validate_positive("agents.runTimeoutMs", *run_timeout_ms)
}

/// The entries need not exist: a list outlives what it names.
fn validate_selection(name: &str, selection: &Selection) -> Result<(), ProfileError> {
    validate_unique(
        name,
        selection
            .listed()
            .unwrap_or_default()
            .iter()
            .map(String::as_str),
    )
}

fn validate_tools(tools: &Tools, model: Option<&AgentModel>) -> Result<(), ProfileError> {
    let Tools {
        web_fetch: _,
        web_search,
        timers: _,
        code_mode,
    } = tools;
    if let Some(search) = web_search {
        validate_web_search(search, model)?;
    }
    if let Some(CodeMode {
        timeout_ms,
        max_tool_calls,
    }) = code_mode
    {
        for (name, value, most) in [
            ("timeoutMs", *timeout_ms, CODE_MODE_TIMEOUT_CEILING_MS),
            (
                "maxToolCalls",
                max_tool_calls.map(u64::from),
                u64::from(CODE_MODE_MAX_TOOL_CALLS),
            ),
        ] {
            if value.is_some_and(|value| !(1..=most).contains(&value)) {
                return Err(invalid(format!(
                    "tools.codeMode.{name} must be between 1 and {most}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_web_search(search: &WebSearch, model: Option<&AgentModel>) -> Result<(), ProfileError> {
    for domain in search.allowed_domains.iter().chain(&search.blocked_domains) {
        validate_text("a domain of tools.webSearch", domain)?;
    }
    let Some(model) = model else {
        return Ok(());
    };
    match model.api_kind.as_str() {
        "openai:responses" => Ok(()),
        "anthropic:messages"
            if search.allowed_domains.is_empty() || search.blocked_domains.is_empty() =>
        {
            Ok(())
        }
        "anthropic:messages" => Err(invalid(
            "tools.webSearch takes allowedDomains or blockedDomains for Anthropic, not both",
        )),
        other => Err(invalid(format!(
            "tools.webSearch needs a model with the API kind openai:responses or anthropic:messages, not {other}"
        ))),
    }
}

fn validate_unique<'a>(name: &str, ids: impl Iterator<Item = &'a str>) -> Result<(), ProfileError> {
    let mut seen = BTreeSet::new();
    for id in ids {
        validate_text(&format!("an ID in {name}"), id)?;
        if !seen.insert(id) {
            return Err(invalid(format!("{name} names {id} twice")));
        }
    }
    Ok(())
}

fn validate_positive(name: &str, value: Option<u64>) -> Result<(), ProfileError> {
    if value == Some(0) {
        return Err(invalid(format!("{name} must be at least 1")));
    }
    Ok(())
}

pub(crate) fn validate_text(name: &str, value: &str) -> Result<(), ProfileError> {
    if value.trim().is_empty() {
        return Err(invalid(format!("{name} must not be empty")));
    }
    Ok(())
}

pub(crate) fn invalid(message: impl Into<String>) -> ProfileError {
    ProfileError::InvalidInput {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn config(value: Value) -> AgentConfig {
        serde_json::from_value(value).expect("config")
    }

    fn refusal<T: std::fmt::Debug>(result: Result<T, ProfileError>) -> String {
        match result {
            Err(ProfileError::InvalidInput { message }) => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn model(provider_id: &str, api_kind: &str) -> ModelConfig {
        ModelConfig {
            provider_id: provider_id.to_owned(),
            api_kind: api_kind.to_owned(),
            model: "default".to_owned(),
        }
    }

    fn openai() -> ModelConfig {
        model("openai", "openai:responses")
    }

    fn environment(environment_id: Option<&str>, directory: Option<&str>) -> SessionEnvironment {
        SessionEnvironment {
            environment_id: environment_id.map(str::to_owned),
            directory: directory.map(str::to_owned),
        }
    }

    #[test]
    fn a_complete_config_is_valid() {
        for value in [
            json!({}),
            json!({
                "instructions": "Review the release.",
                "model": {"providerId": "openai", "apiKind": "openai:responses", "model": "m",
                          "options": {"reasoningEffort": "high", "processingTier": "fast"}},
                "environmentUse": {"access": "exec", "instructions": true, "mcpServers": true},
                "mcpServers": ["linear", "notion"],
                "agents": {"profiles": ["tester"], "installed": "all", "maxDepth": 1},
                "universe": {"environments": "all", "workspaces": ["notes"]},
                "models": ["openai/openai:decisions/gpt-6-luna"],
                "tools": {"webFetch": true, "webSearch": {"allowedDomains": ["a.com"], "blockedDomains": ["b.com"]},
                          "timers": true, "codeMode": {"timeoutMs": 600_000, "maxToolCalls": 1024}},
            }),
            json!({"environmentUse": {"access": "read", "instructions": true, "skills": true}}),
            json!({"workspaces": {"attached": [
                {"path": "/notes", "workspaceId": "notes", "access": "edit"},
                {"path": "/notes-old", "workspaceId": "notes-old", "access": "read"},
            ]}}),
            json!({"workspaces": {"attached": [{"path": "/", "workspaceId": "all", "access": "read"}]}}),
        ] {
            validate_config(&config(value.clone()))
                .unwrap_or_else(|error| panic!("{value}: {error}"));
        }
    }

    #[test]
    fn every_rule_names_the_setting_that_breaks_it() {
        let anthropic =
            json!({"providerId": "anthropic", "apiKind": "anthropic:messages", "model": "m"});
        let completions =
            json!({"providerId": "openai", "apiKind": "openai:completions", "model": "m"});
        let with_options = |options: Value| json!({"model": {"providerId": "openai", "apiKind": "openai:responses", "model": "m", "options": options}});
        let attached = |paths: &[&str]| {
            json!({"workspaces": {"attached": paths.iter().map(|path| {
                json!({"path": path, "workspaceId": "w", "access": "read"})
            }).collect::<Vec<_>>()}})
        };
        for (value, named) in [
            (json!({"instructions": " "}), "instructions"),
            (
                json!({"model": {"providerId": "", "apiKind": "k", "model": "m"}}),
                "model.providerId",
            ),
            (
                json!({"model": {"providerId": "p", "apiKind": "", "model": "m"}}),
                "model.apiKind",
            ),
            (
                json!({"model": {"providerId": "p", "apiKind": "k", "model": ""}}),
                "model.model",
            ),
            (
                with_options(json!({"reasoningEffort": ""})),
                "reasoningEffort",
            ),
            (
                with_options(json!({"maxOutputTokens": 0})),
                "maxOutputTokens",
            ),
            (
                with_options(json!({"inputLimitTokens": 0})),
                "inputLimitTokens",
            ),
            (
                json!({"model": {"providerId": "own", "apiKind": "openai:responses", "model": "m",
                                 "options": {"processingTier": "flex"}}}),
                "processingTier",
            ),
            (
                json!({"environmentUse": {"access": "exec"}, "workspaces": {}}),
                "exclude each other",
            ),
            (
                json!({"environmentUse": {"access": "edit", "mcpServers": true}}),
                "environmentUse.mcpServers",
            ),
            (
                json!({"universe": {"workspaces": ["a", "a"]}}),
                "universe.workspaces names a twice",
            ),
            (json!({"models": ["a", "a"]}), "models names a twice"),
            (attached(&["notes"]), "absolute"),
            (attached(&[""]), "absolute"),
            (attached(&["/notes/"]), "absolute"),
            (attached(&["/a/../b"]), "absolute"),
            (attached(&["/a//b"]), "absolute"),
            (attached(&["/a", "/a"]), "overlap"),
            (attached(&["/a/b", "/a"]), "overlap"),
            (attached(&["/a", "/a/b"]), "overlap"),
            (attached(&["/a", "/"]), "overlap"),
            (
                json!({"workspaces": {"attached": [{"path": "/a", "workspaceId": "", "access": "read"}]}}),
                "workspaceId",
            ),
            (
                json!({"mcpServers": ["a", "b", "a"]}),
                "mcpServers names a twice",
            ),
            (json!({"mcpServers": [""]}), "mcpServers"),
            (
                json!({"agents": {"profiles": ["a", "a"]}}),
                "agents.profiles names a twice",
            ),
            (json!({"agents": {"maxDepth": 0}}), "maxDepth"),
            (json!({"agents": {"maxConcurrent": 0}}), "maxConcurrent"),
            (json!({"agents": {"runTimeoutMs": 0}}), "runTimeoutMs"),
            (
                json!({"tools": {"webSearch": {"blockedDomains": [" "]}}}),
                "webSearch",
            ),
            (
                json!({"model": anthropic, "tools": {"webSearch": {"allowedDomains": ["a"], "blockedDomains": ["b"]}}}),
                "not both",
            ),
            (
                json!({"model": completions, "tools": {"webSearch": {}}}),
                "openai:completions",
            ),
            (
                json!({"tools": {"codeMode": {"timeoutMs": 0}}}),
                "timeoutMs",
            ),
            (
                json!({"tools": {"codeMode": {"timeoutMs": 600_001}}}),
                "timeoutMs",
            ),
            (
                json!({"tools": {"codeMode": {"maxToolCalls": 0}}}),
                "maxToolCalls",
            ),
            (
                json!({"tools": {"codeMode": {"maxToolCalls": 1025}}}),
                "maxToolCalls",
            ),
        ] {
            let message = refusal(validate_config(&config(value.clone())));
            assert!(message.contains(named), "{value}: {message}");
        }
    }

    #[test]
    fn an_environment_names_a_machine_or_a_directory_or_both() {
        for valid in [
            environment(Some("build"), None),
            environment(None, Some("shop")),
            environment(Some("build"), Some("/srv/shop")),
        ] {
            validate_session_environment(&valid).expect("valid environment");
        }
        for (wrong, named) in [
            (environment(None, None), "environmentId, a directory"),
            (environment(Some("a/b"), None), "environmentId"),
            (environment(None, Some("")), "directory"),
            (environment(None, Some("a\0b")), "directory"),
        ] {
            let message = refusal(validate_session_environment(&wrong));
            assert!(message.contains(named), "{wrong:?}: {message}");
        }
    }

    #[test]
    fn a_machine_can_only_be_chosen_together_with_its_use() {
        let choice = environment(Some("build"), None);
        let with_use = config(json!({"environmentUse": {"access": "read"}}));
        validate_environment_choice(&with_use, &choice).expect("allowed");
        assert!(
            refusal(validate_environment_choice(
                &with_use,
                &environment(None, None)
            ))
            .contains("directory")
        );
        for without in [json!({}), json!({"workspaces": {}})] {
            let message = refusal(validate_environment_choice(&config(without), &choice));
            assert!(message.contains("environmentUse"), "{message}");
        }
    }

    #[test]
    fn a_session_stays_on_a_revision_or_follows() {
        let profile = |revision, follow| SessionProfile {
            profile_id: api::ProfileId::new("coder"),
            revision,
            follow,
        };
        for valid in [
            profile(None, false),
            profile(Some(3), false),
            profile(None, true),
        ] {
            validate_session_profile(&valid).expect("valid profile");
        }
        assert!(refusal(validate_session_profile(&profile(Some(3), true))).contains("exclude"));
        assert!(refusal(validate_session_profile(&profile(Some(0), false))).contains("revision"));
    }

    #[test]
    fn the_session_chooses_before_its_profile() {
        let config = config(json!({"environmentUse": {"access": "read"}}));
        let (profile, other, directory) = (Some("a"), Some("b"), Some("in-profile"));
        for (of_profile, own, expected) in [
            (None, None, None),
            (Some((profile, directory)), None, Some((profile, directory))),
            // Its own directory on the machine of the profile.
            (
                Some((profile, directory)),
                Some((None, Some("own"))),
                Some((profile, Some("own"))),
            ),
            // The directory of the profile belongs to the machine of the profile.
            (
                Some((profile, directory)),
                Some((other, None)),
                Some((other, None)),
            ),
            (
                Some((profile, directory)),
                Some((profile, None)),
                Some((profile, directory)),
            ),
            (
                Some((profile, directory)),
                Some((other, Some("own"))),
                Some((other, Some("own"))),
            ),
            (None, Some((other, Some("own"))), Some((other, Some("own")))),
            // A directory alone is no machine, and one without a machine is nobody's.
            (None, Some((None, Some("own"))), None),
            (Some((None, directory)), None, None),
            (
                Some((None, directory)),
                Some((other, None)),
                Some((other, None)),
            ),
        ] {
            let make = |pair: (Option<&str>, Option<&str>)| environment(pair.0, pair.1);
            let resolved = resolve_config(
                &config,
                of_profile.map(make).as_ref(),
                own.map(make).as_ref(),
                &openai(),
            )
            .expect("resolve");
            assert_eq!(
                resolved.config.environment,
                expected.map(make),
                "{of_profile:?} and {own:?}"
            );
        }
    }

    #[test]
    fn a_choice_has_no_effect_without_environment_use() {
        let own = environment(Some("build"), None);
        let resolved =
            resolve_config(&AgentConfig::default(), None, Some(&own), &openai()).unwrap();
        assert_eq!(resolved.config.environment, None);
        assert_eq!(resolved.config.environment_use, None);
    }

    #[test]
    fn defaults_are_filled_in_and_the_rest_is_kept() {
        let resolved = resolve_config(
            &config(json!({
                "instructions": "Review.",
                "mcpServers": ["linear"],
                "agents": {"profiles": ["tester"], "maxConcurrent": 3},
                "tools": {"timers": true, "codeMode": {"maxToolCalls": 5}},
            })),
            None,
            None,
            &openai(),
        )
        .expect("resolve");
        assert_eq!(resolved.instructions.as_deref(), Some("Review."));
        assert_eq!(
            serde_json::to_value(&resolved.config).unwrap(),
            json!({
                "model": {"providerId": "openai", "apiKind": "openai:responses", "model": "default"},
                "mcpServers": ["linear"],
                "agents": {"profiles": ["tester"], "maxDepth": 2, "maxConcurrent": 3},
                "tools": {"timers": true, "codeMode": {"timeoutMs": 60_000, "maxToolCalls": 5}},
            })
        );
    }

    #[test]
    fn the_model_may_change_but_not_its_provider() {
        let with_model = |provider_id: &str, api_kind: &str| {
            config(
                json!({"model": {"providerId": provider_id, "apiKind": api_kind, "model": "new",
                                   "options": {"reasoningEffort": "low"}}}),
            )
        };
        let resolved = resolve_config(
            &with_model("openai", "openai:responses"),
            None,
            None,
            &openai(),
        )
        .expect("another model of the provider");
        assert_eq!(resolved.config.model.model, "new");
        assert_eq!(
            resolved.config.model.options.reasoning_effort.as_deref(),
            Some("low")
        );
        for (provider_id, api_kind) in [
            ("anthropic", "anthropic:messages"),
            ("openai", "openai:completions"),
            ("own", "openai:responses"),
        ] {
            let result = resolve_config(&with_model(provider_id, api_kind), None, None, &openai());
            assert!(refusal(result).contains("fixed"));
        }
    }

    #[test]
    fn the_fixed_model_counts_for_the_rules_of_its_provider() {
        let search = config(
            json!({"tools": {"webSearch": {"allowedDomains": ["a"], "blockedDomains": ["b"]}}}),
        );
        validate_config(&search).expect("no model, no provider to check");
        resolve_config(&search, None, None, &openai()).expect("OpenAI takes both lists");
        let anthropic = model("anthropic", "anthropic:messages");
        assert!(refusal(resolve_config(&search, None, None, &anthropic)).contains("not both"));
    }
}
