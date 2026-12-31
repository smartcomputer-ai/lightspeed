//! The old configuration of a profile or session, and what it comes to in the new structure.
//! Needs no database.

use api::{
    AgentConfig, AgentModel, Agents, CodeMode, CompactionPolicy, EnvironmentAccess, EnvironmentUse,
    ModelConfig, ModelOptions, ModelProcessingTier, ProfileDocument, ProfileId, ProfileLifecycle,
    SelectAll, Selection, SessionEnvironment, Tools, WebSearch, WorkspaceAccess,
    WorkspaceAttachment, Workspaces,
};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Map, Value};

/// What has no place in the new structure, for the person who runs this.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Notes {
    pub dropped: Vec<String>,
    /// What somebody has to look at.
    pub attention: Vec<String>,
}

impl Notes {
    fn add(&mut self, what: impl Into<String>) {
        self.dropped.push(what.into());
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Converted {
    pub config: AgentConfig,
    pub environment: Option<SessionEnvironment>,
    pub notes: Notes,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum OldInstructions {
    None,
    Text(String),
    Blob(String),
}

pub(super) fn old_instructions(document: &Value) -> Result<OldInstructions, String> {
    let instructions = &document["instructions"];
    match (instructions["type"].as_str(), instructions) {
        (_, Value::Null) => Ok(OldInstructions::None),
        (Some("text"), _) => Ok(OldInstructions::Text(field(instructions, "text")?)),
        (Some("textRef"), _) => Ok(OldInstructions::Blob(field(instructions, "blobRef")?)),
        _ => Err("the instructions have an unknown form".to_owned()),
    }
}

/// `instructions` is the text behind [`old_instructions`].
pub(super) fn convert_profile(
    document: &Value,
    instructions: Option<String>,
    default_model: Option<&ModelConfig>,
) -> Result<(ProfileDocument, Notes), String> {
    let config = document.get("config").cloned().unwrap_or(Value::Null);
    let mut converted = convert_config(config, User::Profile, default_model)?;
    note_unknown(document, "", &mut converted.notes);
    converted.config.instructions = instructions.filter(|text| !text.trim().is_empty());
    let delete_after_close_ms: Option<u64> = match document.get("retention") {
        None | Some(Value::Null) => None,
        Some(retention) => Some(field(retention, "deleteAfterCloseMs")?),
    };
    let document = ProfileDocument {
        config: converted.config,
        environment: converted.environment,
        metadata: match document.get("metadata") {
            None => Default::default(),
            Some(metadata) => decode(metadata.clone())?,
        },
        lifecycle: delete_after_close_ms.map(|duration| ProfileLifecycle {
            delete_after_close_ms: Some(duration),
        }),
    };
    profiles::validate_profile_document(&document).map_err(|error| error.to_string())?;
    Ok((document, converted.notes))
}

/// Whose configuration it is. A session also has the machine that it works on.
#[derive(Clone, Copy)]
pub(super) enum User<'a> {
    Profile,
    Session { active: Option<&'a str> },
}

/// Translates and checks nothing. `default_model` is used if there are options but no model,
/// because options belong to a model now.
pub(super) fn convert_config(
    config: Value,
    user: User<'_>,
    default_model: Option<&ModelConfig>,
) -> Result<Converted, String> {
    let mut notes = Notes::default();
    note_unknown(&config, "config", &mut notes);
    let OldConfig {
        model,
        generation,
        limits,
        context,
        features,
    } = or_default(config)?;
    if let Some(max_turns) = limits.max_turns.filter(|turns| *turns > 0) {
        notes.add(format!(
            "maxTurns {max_turns}: only a single run can have a limit now"
        ));
    }
    let machine = choose_machine(&features, user, &mut notes);
    let agents = convert_agents(features.subagents, machine.installed_agents, &mut notes);
    Ok(Converted {
        config: AgentConfig {
            instructions: None,
            model: convert_model(model, generation, context, default_model, &mut notes),
            environment_use: machine.environment_use,
            workspaces: machine.workspaces,
            mcp_servers: convert_mcp_servers(features.mcp, &mut notes),
            agents,
            universe: None,
            models: Default::default(),
            tools: Tools {
                web_fetch: features.web.fetch.is_some(),
                web_search: features.web.search.map(|search| WebSearch {
                    allowed_domains: search.allowed_domains,
                    blocked_domains: search.blocked_domains,
                }),
                timers: features.timers.is_some(),
                code_mode: features
                    .code_mode
                    .map(|code_mode| convert_code_mode(code_mode, &mut notes)),
            },
        },
        environment: machine.environment,
        notes,
    })
}

fn convert_model(
    model: Option<ModelConfig>,
    generation: OldGeneration,
    context: OldContext,
    default_model: Option<&ModelConfig>,
    notes: &mut Notes,
) -> Option<AgentModel> {
    if generation
        .tool_choice
        .is_some_and(|choice| choice != "auto" && choice["type"] != "auto")
    {
        notes.add("toolChoice");
    }
    let options = ModelOptions {
        reasoning_effort: generation
            .reasoning_effort
            .filter(|effort| !effort.trim().is_empty()),
        max_output_tokens: positive(generation.max_output_tokens, "maxOutputTokens", notes),
        processing_tier: generation.processing_tier,
        parallel_tool_use: generation.parallel_tool_use,
        input_limit_tokens: positive(context.input_limit_tokens, "inputLimitTokens", notes),
        compaction: context.compaction,
    };
    let model = match model {
        Some(model) => model,
        None if options.is_default() => return None,
        None => match default_model {
            Some(model) => {
                notes.add(format!(
                    "following the default model: there are options for the model, so it is fixed to {} now",
                    model.model
                ));
                model.clone()
            }
            None => {
                notes.add("the options of the model (reasoning effort, compaction and so on), because no model is named");
                return None;
            }
        },
    };
    Some(AgentModel {
        options,
        ..AgentModel::from(model)
    })
}

#[derive(Default)]
struct Place {
    environment_use: Option<EnvironmentUse>,
    environment: Option<SessionEnvironment>,
    workspaces: Option<Workspaces>,
    /// The agents that are installed there could be started.
    installed_agents: bool,
}

/// One machine, or the attached workspaces if there is none.
fn choose_machine(features: &OldFeatures, user: User<'_>, notes: &mut Notes) -> Place {
    let attached = &features.environments.environments;
    let is = |id: &str| {
        attached
            .iter()
            .find(|machine| machine.environment_id.as_deref() == Some(id))
    };
    let active = match user {
        User::Session { active } => active.and_then(is),
        User::Profile => None,
    };
    let default = || attached.iter().find(|machine| machine.default);
    let only = || match attached.as_slice() {
        [only] => Some(only),
        _ => None,
    };
    let chosen = active
        .or_else(default)
        .or_else(only)
        // `inherit` stands for the machine of the parent, and is not a machine of its own.
        .filter(|machine| machine.environment_id.is_some());
    let grant = chosen.or_else(|| attached.iter().find(|machine| machine.inherit));

    match (chosen, user) {
        (Some(machine), User::Session { .. }) if active.is_none() => notes.add(format!(
            "having no active machine: it works on {} now",
            machine.name()
        )),
        (Some(machine), User::Profile) if !machine.default => notes.add(format!(
            "machine {} not being the default: sessions start on it now",
            machine.name()
        )),
        _ => {}
    }
    for machine in attached {
        if grant != Some(machine) && !machine.inherit {
            notes.add(format!("machine {}", machine.name()));
        }
    }
    if chosen.is_none()
        && let Some(directory) = grant.and_then(|machine| machine.working_directory.as_ref())
    {
        notes.add(format!(
            "the working directory {directory} on the machine of the parent: the parent's directory counts now"
        ));
    }
    if features.environments.selection {
        notes.add("choosing the machine by the agent itself");
    }

    let Some(grant) = grant else {
        let workspaces = convert_workspaces(&features.vfs, notes);
        let widest = attached.iter().map(|machine| machine.access).max();
        let environment_use = match widest {
            // It says how a machine may be used that somebody chooses later.
            Some(access) if workspaces.is_none() => {
                Some(environment_use(features, access.into(), notes))
            }
            _ => {
                note_machine_grants(features, notes);
                None
            }
        };
        return Place {
            installed_agents: environment_use.as_ref().is_some_and(|(_, agents)| *agents),
            environment_use: environment_use.map(|(environment_use, _)| environment_use),
            environment: None,
            workspaces,
        };
    };
    for workspace in &features.vfs.workspaces {
        notes.add(format!("workspace {} beside a machine", workspace.name()));
    }
    let (environment_use, installed_agents) = environment_use(features, grant.access.into(), notes);
    Place {
        installed_agents,
        environment_use: Some(environment_use),
        environment: chosen.map(|machine| SessionEnvironment {
            environment_id: machine.environment_id.clone(),
            directory: machine
                .working_directory
                .clone()
                .filter(|directory| !directory.trim().is_empty()),
        }),
        workspaces: None,
    }
}

fn note_machine_grants(features: &OldFeatures, notes: &mut Notes) {
    if features.mcp.environment.is_some() {
        notes.add("MCP servers of the machine, because there is none");
    }
    if features
        .subagents
        .as_ref()
        .is_some_and(|subagents| subagents.allow_environment_agents)
    {
        notes.add("agents of the machine, because there is none");
    }
}

/// How the machine may be used, and whether its agents could be started.
fn environment_use(
    features: &OldFeatures,
    access: EnvironmentAccess,
    notes: &mut Notes,
) -> (EnvironmentUse, bool) {
    let can_execute = access == EnvironmentAccess::Exec;
    let mut needs_exec = |granted: bool, what: &str| {
        if granted && !can_execute {
            notes.add(format!("{what} of the machine, which need exec"));
        }
        granted && can_execute
    };
    let mcp_servers = needs_exec(features.mcp.environment.is_some(), "MCP servers");
    let agents = needs_exec(
        features
            .subagents
            .as_ref()
            .is_some_and(|subagents| subagents.allow_environment_agents),
        "agents",
    );
    if let Some(mcp) = features.mcp.environment.as_ref().filter(|_| mcp_servers) {
        if mcp.approval.as_deref() == Some("always") {
            notes.attention.push(
                "calls to the MCP servers of the machine no longer wait for approval".to_owned(),
            );
        }
        if mcp.exposure.as_deref() == Some("inject") {
            notes.add("listing all tools of the machine's MCP servers: the model searches now");
        }
        if let Some(servers) = &mcp.servers {
            notes.add(format!(
                "the selection of MCP servers of the machine ({}): all are offered now",
                servers.join(", ")
            ));
        }
    }
    let environments = &features.environments;
    let mut sourced = |source: &Option<OldSource>, what: &str| {
        if let Some(roots) = source.as_ref().and_then(|source| source.roots.as_ref()) {
            notes.add(format!("folders for {what}: {}", roots.join(", ")));
        }
        source.is_some()
    };
    let environment_use = EnvironmentUse {
        access,
        instructions: sourced(&environments.prompts, "instructions"),
        skills: sourced(&environments.skills, "skills"),
        mcp_servers,
    };
    (environment_use, agents)
}

fn convert_workspaces(vfs: &OldVfs, notes: &mut Notes) -> Option<Workspaces> {
    let mut attached = Vec::new();
    for workspace in &vfs.workspaces {
        match &workspace.workspace_id {
            Some(workspace_id) => attached.push(WorkspaceAttachment {
                path: workspace.path.clone(),
                workspace_id: workspace_id.clone(),
                access: workspace.access,
            }),
            None => notes.add(format!("snapshot at {}", workspace.path)),
        }
    }
    if attached.is_empty() {
        return None;
    }
    if let Some(directory) = &vfs.working_directory {
        notes.add(format!("the working directory {directory} in workspaces"));
    }
    for (source, what) in [(&vfs.prompts, "instructions"), (&vfs.skills, "skills")] {
        if let Some(roots) = source.as_ref().and_then(|source| source.roots.as_ref()) {
            notes.add(format!("folders for {what}: {}", roots.join(", ")));
        }
    }
    Some(Workspaces {
        attached,
        instructions: vfs.prompts.is_some(),
        skills: vfs.skills.is_some(),
    })
}

fn convert_mcp_servers(mcp: OldMcp, notes: &mut Notes) -> Vec<String> {
    let mut servers = Vec::new();
    for server in mcp.servers {
        if let Some(tools) = server.tools {
            notes.add(format!(
                "the list of tools of MCP server {} ({}): its own list counts now",
                server.server_id,
                tools.join(", ")
            ));
        }
        if !servers.contains(&server.server_id) {
            servers.push(server.server_id);
        }
    }
    servers
}

fn convert_agents(
    subagents: Option<OldSubagents>,
    installed: bool,
    notes: &mut Notes,
) -> Option<Agents> {
    let subagents = subagents?;
    let mut profiles: Vec<String> = Vec::new();
    for agent in subagents.agents {
        let id = agent.profile_id.to_string();
        if !profiles.contains(&id) {
            profiles.push(id);
        }
    }
    let agents = Agents {
        max_depth: subagents
            .max_depth
            .filter(|depth| *depth != harness::SUBAGENT_DEFAULT_MAX_DEPTH),
        max_concurrent: subagents
            .max_concurrent
            .filter(|most| *most != harness::SUBAGENT_DEFAULT_MAX_CONCURRENT),
        run_timeout_ms: positive(subagents.run_timeout_ms, "runTimeoutMs", notes),
        installed: if installed {
            Selection::All(SelectAll::All)
        } else {
            Selection::default()
        },
        ..Default::default()
    };
    let has_effect = installed || !profiles.is_empty();
    has_effect.then_some(Agents {
        profiles: Selection::Listed(profiles),
        ..agents
    })
}

fn convert_code_mode(code_mode: OldCodeMode, notes: &mut Notes) -> CodeMode {
    if let Some(tools) = code_mode.allowed_tools {
        notes.add(format!(
            "the list of tools for code mode ({}): it can call all tools of the session now",
            tools.join(", ")
        ));
    }
    let defaults = harness::CodeModeLimits::default();
    for (name, value, default) in [
        (
            "maxMemoryBytes",
            code_mode.max_memory_bytes,
            defaults.max_memory_bytes,
        ),
        (
            "maxStackBytes",
            code_mode.max_stack_bytes,
            defaults.max_stack_bytes,
        ),
        (
            "maxSourceBytes",
            code_mode.max_source_bytes,
            defaults.max_source_bytes,
        ),
        (
            "maxCatalogBytes",
            code_mode.max_catalog_bytes,
            defaults.max_catalog_bytes,
        ),
        (
            "maxRequestBytes",
            code_mode.max_request_bytes,
            defaults.max_request_bytes,
        ),
        (
            "maxResultBytes",
            code_mode.max_result_bytes,
            defaults.max_result_bytes,
        ),
        (
            "maxOutputBytes",
            code_mode.max_output_bytes,
            defaults.max_output_bytes,
        ),
        (
            "maxOutstandingToolCalls",
            code_mode.max_outstanding_tool_calls,
            u64::from(defaults.max_outstanding_tool_calls),
        ),
    ] {
        if let Some(value) = value.filter(|value| *value != default) {
            notes.add(format!("{name} {value} of code mode"));
        }
    }
    CodeMode {
        timeout_ms: code_mode
            .timeout_ms
            .filter(|timeout| *timeout != defaults.timeout_ms),
        max_tool_calls: code_mode
            .max_tool_calls
            .filter(|most| *most != defaults.max_tool_calls),
    }
}

/// Zero never meant anything but "no limit", and is refused now.
fn positive<T: Default + PartialEq>(value: Option<T>, name: &str, notes: &mut Notes) -> Option<T> {
    if value == Some(T::default()) {
        notes.add(format!("{name} 0: there is no limit now"));
    }
    value.filter(|value| *value != T::default())
}

/// The settings that are read here. Documents may have older ones too. The runtime hasn't
/// known those for long and ignored them, so all that is lost is what somebody once wrote.
const KNOWN: &[(&str, &[&str])] = &[
    (
        "",
        &[
            "config",
            "instructions",
            "metadata",
            "retention",
            super::FAILED_KEY,
        ],
    ),
    (
        "config",
        &["model", "generation", "limits", "context", "features"],
    ),
    ("config.model", &["providerId", "apiKind", "model"]),
    (
        "config.generation",
        &[
            "maxOutputTokens",
            "reasoningEffort",
            "toolChoice",
            "parallelToolUse",
            "processingTier",
        ],
    ),
    ("config.limits", &["maxTurns"]),
    ("config.context", &["compaction", "inputLimitTokens"]),
    (
        "config.features",
        &[
            "vfs",
            "web",
            "subagents",
            "codeMode",
            "timers",
            "environments",
            "mcp",
        ],
    ),
    (
        "config.features.vfs",
        &[
            "version",
            "workingDirectory",
            "workspaces",
            "prompts",
            "skills",
        ],
    ),
    ("config.features.vfs.prompts", &["roots"]),
    ("config.features.vfs.skills", &["roots"]),
    ("config.features.web", &["version", "fetch", "search"]),
    (
        "config.features.web.search",
        &["allowedDomains", "blockedDomains"],
    ),
    (
        "config.features.subagents",
        &[
            "version",
            "agents",
            "allowEnvironmentAgents",
            "maxDepth",
            "maxConcurrent",
            "runTimeoutMs",
        ],
    ),
    (
        "config.features.environments",
        &["version", "selection", "prompts", "skills", "environments"],
    ),
    ("config.features.environments.prompts", &["roots"]),
    ("config.features.environments.skills", &["roots"]),
    (
        "config.features.environments.environments",
        &[
            "environmentId",
            "inherit",
            "default",
            "access",
            "workingDirectory",
        ],
    ),
    (
        "config.features.mcp",
        &["version", "servers", "environment"],
    ),
    ("config.features.mcp.servers", &["serverId", "tools"]),
    (
        "config.features.mcp.environment",
        &["exposure", "approval", "servers"],
    ),
];

fn note_unknown(value: &Value, path: &str, notes: &mut Notes) {
    match value {
        Value::Array(items) => items
            .iter()
            .for_each(|item| note_unknown(item, path, notes)),
        Value::Object(fields) => {
            let Some((_, known)) = KNOWN.iter().find(|(known, _)| *known == path) else {
                return;
            };
            for (key, value) in fields {
                let path = [path, key].map(str::to_owned).join(".");
                if known.contains(&key.as_str()) {
                    // A profile's configuration is walked on its own.
                    if path != ".config" {
                        note_unknown(value, &path, notes);
                    }
                } else if !is_empty(value) {
                    notes.add(format!(
                        "{} {value}, an older setting without effect",
                        path.trim_start_matches('.')
                    ));
                }
            }
        }
        _ => {}
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

/// The log has the same document in the spelling of the harness. This gives it the one of
/// the API.
pub(super) fn from_log(mut config: Value) -> Result<Value, String> {
    camel_case_keys(&mut config);
    if let Some(kind) = config.pointer_mut("/model/apiKind") {
        let parsed: harness::ProviderApiKind = decode(kind.clone())?;
        *kind = api_projection::api_kind_to_str(&parsed).into();
    }
    if let Some(mode) = config.pointer_mut("/context/compaction/mode")
        && let Some(name) = mode.as_str()
    {
        *mode = camel_case(name).into();
    }
    if let Some(Value::Array(workspaces)) = config.pointer_mut("/features/vfs/workspaces") {
        for workspace in workspaces.iter_mut().filter_map(Value::as_object_mut) {
            if let Some(Value::Object(target)) = workspace.remove("target") {
                workspace.extend(target);
            }
        }
    }
    Ok(config)
}

fn camel_case_keys(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            *fields = std::mem::take(fields)
                .into_iter()
                .map(|(key, mut value)| {
                    camel_case_keys(&mut value);
                    (camel_case(&key), value)
                })
                .collect::<Map<_, _>>();
        }
        Value::Array(items) => items.iter_mut().for_each(camel_case_keys),
        _ => {}
    }
}

fn camel_case(name: &str) -> String {
    let mut words = name.split('_');
    let mut result = words.next().unwrap_or_default().to_owned();
    for word in words {
        let (first, rest) = word.split_at(word.len().min(1));
        result.push_str(&first.to_ascii_uppercase());
        result.push_str(rest);
    }
    result
}

fn field<T: DeserializeOwned>(value: &Value, name: &str) -> Result<T, String> {
    decode(value[name].clone()).map_err(|error| format!("{name}: {error}"))
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|error| error.to_string())
}

fn or_default<T: DeserializeOwned + Default>(value: Value) -> Result<T, String> {
    decode::<Option<T>>(value).map(Option::unwrap_or_default)
}

/// Old documents write `null` for some settings that they don't have.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
    deserializer: D,
) -> Result<T, D::Error> {
    Option::deserialize(deserializer).map(Option::unwrap_or_default)
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldConfig {
    model: Option<ModelConfig>,
    #[serde(deserialize_with = "nullable")]
    generation: OldGeneration,
    #[serde(deserialize_with = "nullable")]
    limits: OldLimits,
    #[serde(deserialize_with = "nullable")]
    context: OldContext,
    #[serde(deserialize_with = "nullable")]
    features: OldFeatures,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldLimits {
    max_turns: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldGeneration {
    max_output_tokens: Option<u32>,
    reasoning_effort: Option<String>,
    tool_choice: Option<Value>,
    parallel_tool_use: Option<bool>,
    processing_tier: Option<ModelProcessingTier>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldContext {
    input_limit_tokens: Option<u32>,
    compaction: Option<CompactionPolicy>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldFeatures {
    #[serde(deserialize_with = "nullable")]
    vfs: OldVfs,
    #[serde(deserialize_with = "nullable")]
    web: OldWeb,
    subagents: Option<OldSubagents>,
    code_mode: Option<OldCodeMode>,
    timers: Option<Value>,
    #[serde(deserialize_with = "nullable")]
    environments: OldEnvironments,
    #[serde(deserialize_with = "nullable")]
    mcp: OldMcp,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldVfs {
    working_directory: Option<String>,
    workspaces: Vec<OldWorkspace>,
    prompts: Option<OldSource>,
    skills: Option<OldSource>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldWorkspace {
    path: String,
    workspace_id: Option<String>,
    access: WorkspaceAccess,
}

impl OldWorkspace {
    fn name(&self) -> &str {
        self.workspace_id.as_deref().unwrap_or(&self.path)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct OldSource {
    roots: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct OldWeb {
    fetch: Option<Value>,
    search: Option<OldWebSearch>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldWebSearch {
    #[serde(deserialize_with = "nullable")]
    allowed_domains: Vec<String>,
    blocked_domains: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldSubagents {
    agents: Vec<OldAgent>,
    allow_environment_agents: bool,
    max_depth: Option<u32>,
    max_concurrent: Option<u32>,
    run_timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldAgent {
    profile_id: ProfileId,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldCodeMode {
    allowed_tools: Option<Vec<String>>,
    timeout_ms: Option<u64>,
    max_memory_bytes: Option<u64>,
    max_stack_bytes: Option<u64>,
    max_source_bytes: Option<u64>,
    max_catalog_bytes: Option<u64>,
    max_request_bytes: Option<u64>,
    max_result_bytes: Option<u64>,
    max_output_bytes: Option<u64>,
    max_tool_calls: Option<u32>,
    max_outstanding_tool_calls: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OldEnvironments {
    selection: bool,
    prompts: Option<OldSource>,
    skills: Option<OldSource>,
    environments: Vec<OldEnvironment>,
}

#[derive(PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldEnvironment {
    environment_id: Option<String>,
    #[serde(default)]
    inherit: bool,
    #[serde(default)]
    default: bool,
    access: OldAccess,
    working_directory: Option<String>,
}

impl OldEnvironment {
    fn name(&self) -> &str {
        self.environment_id.as_deref().unwrap_or("of the parent")
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "camelCase")]
enum OldAccess {
    Read,
    Edit,
    /// `jobs` was once a level above.
    #[serde(alias = "jobs")]
    Exec,
}

impl From<OldAccess> for EnvironmentAccess {
    fn from(access: OldAccess) -> Self {
        match access {
            OldAccess::Read => Self::Read,
            OldAccess::Edit => Self::Edit,
            OldAccess::Exec => Self::Exec,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct OldMcp {
    servers: Vec<OldMcpServer>,
    environment: Option<OldEnvironmentMcp>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldMcpServer {
    server_id: String,
    tools: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct OldEnvironmentMcp {
    exposure: Option<String>,
    approval: Option<String>,
    servers: Option<Vec<String>>,
}
