//! The tools with which an agent finds and reads other agents, gives them another
//! configuration, and looks up what its universe has. They run the methods of the API with the
//! authority of the calling session. What it may see and choose comes on top of that.
use super::agent_models::model_entry;
use super::*;
use crate::model_handles::{Fields, resolve_session, universe_kind};
use api::{SessionEventKindView, SessionEventView};
use harness::{
    AgentsConfig, Selection, SessionEnvironment, UniverseConfig,
    storage::{SessionEngine, SessionRecord},
};
use serde_json::{Value, json};
use store_pg::HandleKind::Session;
use tools::{
    agent_configure::{AgentConfigureArgs, AgentConfigureOutput},
    agent_list::{
        AgentDirectoryEntry, AgentListArgs, AgentListEntry, AgentListOutput, AgentListScope,
        AgentRelation, bounded_label,
    },
    agent_read::{AgentReadArgs, AgentReadEntry, AgentReadOutput},
    agents::{AgentStartArgs, SubagentTarget},
    universe::{
        UniverseEntry, UniverseKind, UniverseListArgs, UniverseListOutput, UniverseReadArgs,
        UniverseReadOutput,
    },
};

/// Matches in one answer. A page of the database that has more is still shown in full.
const PAGE_SIZE: usize = 50;
/// How many pages of the database one call looks through.
const MAX_PAGES: usize = 10;
const ENTRY_CHARS: usize = 700;
/// One run is shown with longer texts.
const RUN_ENTRY_CHARS: usize = 8_000;
const MAX_ANSWER_CHARS: usize = 40_000;

/// Who calls: a session with what its configuration allows in the current run.
#[derive(Clone, Debug)]
pub struct AgentCaller {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub agents: Option<AgentsConfig>,
    pub universe: Option<UniverseConfig>,
    /// Models that it can ask with `model_call`.
    pub models: Selection,
    pub environment: Option<SessionEnvironment>,
}

impl AgentCaller {
    pub fn new(request: &harness::ToolInvocationCallRequest) -> Self {
        Self {
            session_id: request.session_id.clone(),
            run_id: request.run_id,
            agents: request.agents_policy.clone(),
            universe: request.universe_policy.clone(),
            models: request.models_policy.clone(),
            environment: request.environment.clone(),
        }
    }

    pub fn of_batch(request: &harness::ToolInvocationBatchRequest) -> Self {
        Self {
            session_id: request.session_id.clone(),
            run_id: request.run_id,
            agents: request.agents_policy.clone(),
            universe: request.universe_policy.clone(),
            models: request.models_policy.clone(),
            environment: request.environment.clone(),
        }
    }

    /// What a call of `agent_start` starts, if the caller may start it.
    pub fn start_target(&self, args: &AgentStartArgs) -> Result<SubagentTarget, AgentApiError> {
        let call = args.environment.as_ref();
        self.check_environment(call.and_then(|call| call.environment_id.as_deref()))?;
        if let Some(profile_id) = &args.profile {
            self.check_profile(profile_id)?;
            return Ok(SubagentTarget::Profile {
                profile_id: profile_id.clone(),
                environment: args.environment.clone(),
                caller_environment: self.environment.clone(),
            });
        }
        let environment = crate::agents::called_environment(call, self.environment.as_ref());
        if let Some(config) = &args.config {
            if !self.agents.as_ref().is_some_and(|agents| agents.configure) {
                return Err(AgentApiError::rejected(
                    "you may not write the configuration of an agent (agents.configure). Start a profile",
                ));
            }
            let config =
                crate::agents::child_config(config).map_err(AgentApiError::invalid_request)?;
            // Without environmentUse, it has no use for a machine.
            if config.environment_use.is_none() && call.is_some() {
                return Err(AgentApiError::invalid_request(
                    "an environment needs environmentUse in config",
                ));
            }
            return Ok(SubagentTarget::Config {
                environment: environment.filter(|_| config.environment_use.is_some()),
            });
        }
        let agent_id = args.installed_agent.clone().unwrap_or_default();
        if !self
            .agents
            .as_ref()
            .is_some_and(|agents| agents.installed.contains(&agent_id))
        {
            return Err(AgentApiError::rejected(format!(
                "installed agent {agent_id} is not on the list in your configuration (agents.installed)"
            )));
        }
        crate::agents::external_options(args.options.clone().unwrap_or_default())
            .map_err(AgentApiError::invalid_request)?;
        let environment = environment.ok_or_else(|| {
            AgentApiError::invalid_request(
                "you have no environment, so name the one with the installed agent",
            )
        })?;
        Ok(SubagentTarget::External {
            external: harness::SubagentExternalConfig {
                environment_id: environment.environment_id,
                agent_id,
            },
            directory: environment.directory,
        })
    }

    pub(crate) fn reaches_all(&self) -> bool {
        self.agents
            .as_ref()
            .is_some_and(|agents| agents.reach.is_some())
    }

    /// The machine of the session itself always counts as listed.
    fn may_choose_environment(&self, id: &str) -> bool {
        self.environment
            .as_ref()
            .is_some_and(|own| own.environment_id == id)
            || self
                .universe
                .as_ref()
                .is_some_and(|universe| universe.environments.contains(id))
    }

    pub(crate) fn check_environment(&self, id: Option<&str>) -> Result<(), AgentApiError> {
        match id {
            Some(id) if !self.may_choose_environment(id) => Err(AgentApiError::rejected(
                "choose your own environment or one listed in your configuration (universe.environments)",
            )),
            _ => Ok(()),
        }
    }

    pub(crate) fn check_profile(&self, id: &str) -> Result<(), AgentApiError> {
        let listed = self.agents.as_ref().map(|agents| &agents.profiles);
        if listed.is_some_and(|profiles| profiles.contains(id)) {
            return Ok(());
        }
        let allowed = match listed.and_then(Selection::listed) {
            Some(ids) if !ids.is_empty() => format!("Allowed: {}", ids.join(", ")),
            _ => "None are allowed".to_owned(),
        };
        Err(AgentApiError::rejected(format!(
            "profile {id} is not on the list in your configuration (agents.profiles). {allowed}"
        )))
    }

    /// What the caller may look up of a kind. Its own machine is there with any list.
    fn lookup(&self, kind: UniverseKind) -> Result<Selection, AgentApiError> {
        let universe = self.universe.as_ref();
        let agents = self.agents.as_ref();
        let selection = match kind {
            UniverseKind::Environment => {
                match universe.map(|universe| universe.environments.clone()) {
                    Some(Selection::Listed(mut ids)) => {
                        ids.extend(
                            self.environment
                                .iter()
                                .map(|own| own.environment_id.clone()),
                        );
                        Some(Selection::Listed(ids))
                    }
                    selection => selection,
                }
            }
            UniverseKind::McpServer => universe.map(|universe| universe.mcp_servers.clone()),
            UniverseKind::Workspace => universe.map(|universe| universe.workspaces.clone()),
            UniverseKind::Profile => agents.map(|agents| agents.profiles.clone()),
            UniverseKind::Model if self.may_configure() => Some(Selection::ALL),
            UniverseKind::Model if !self.models.is_none() => {
                return Err(AgentApiError::rejected(
                    "name an operation to find the models that you can ask with model_call: generate, decide, image or transcribe",
                ));
            }
            UniverseKind::Model => None,
        };
        looked_up(selection)
    }

    /// The models that it can ask with `model_call`.
    pub(super) fn callable_models(&self) -> Result<Selection, AgentApiError> {
        looked_up(Some(self.models.clone()))
    }

    /// Whether it writes configurations, for its children or itself, which name a model.
    pub(super) fn may_configure(&self) -> bool {
        self.agents
            .as_ref()
            .is_some_and(|agents| agents.configure || agents.configure_self)
    }
}

/// A selection that has something in it.
fn looked_up(selection: Option<Selection>) -> Result<Selection, AgentApiError> {
    selection
        .filter(|selection| !selection.is_none())
        .ok_or_else(|| AgentApiError::rejected("your configuration doesn't allow to look these up"))
}

#[derive(Debug)]
pub enum AgentToolCall {
    List(AgentListArgs),
    Read(AgentReadArgs),
    Configure(AgentConfigureArgs),
    UniverseList(UniverseListArgs),
    UniverseRead(UniverseReadArgs),
}

impl AgentToolCall {
    pub fn handles(tool: &str) -> bool {
        Self::parse(tool, b"").is_some()
    }

    /// `None` if `tool` is none of these.
    pub fn parse(tool: &str, arguments: &[u8]) -> Option<Result<Self, String>> {
        // Validate the arguments after resolving model handles in the calling universe.
        fn read<T: serde::de::DeserializeOwned>(arguments: &[u8]) -> Result<T, String> {
            serde_json::from_slice(arguments)
                .map_err(|error| format!("invalid JSON tool arguments: {error}"))
        }
        Some(match tool {
            tools::agent_list::AGENT_LIST_TOOL_ID => read(arguments).map(Self::List),
            tools::agent_read::AGENT_READ_TOOL_ID => read(arguments).map(Self::Read),
            tools::agent_configure::AGENT_CONFIGURE_TOOL_ID => read(arguments).map(Self::Configure),
            tools::universe::UNIVERSE_LIST_TOOL_ID => read(arguments).map(Self::UniverseList),
            tools::universe::UNIVERSE_READ_TOOL_ID => read(arguments).map(Self::UniverseRead),
            _ => return None,
        })
    }
}

fn answer(output: impl serde::Serialize) -> Result<Value, AgentApiError> {
    serde_json::to_value(output).map_err(|error| AgentApiError::internal(error.to_string()))
}

fn out_of_reach() -> AgentApiError {
    AgentApiError::rejected("there is no such agent, or you can't see it")
}

fn root(record: &SessionRecord) -> &SessionId {
    record
        .origin
        .as_ref()
        .map_or(&record.session_id, |origin| &origin.root_session_id)
}

impl GatewayAgentApi {
    pub(crate) async fn run_agent_tool(
        &self,
        caller: &AgentCaller,
        call: AgentToolCall,
    ) -> Result<Value, AgentApiError> {
        let authority = self
            .agent_authority(&caller.session_id, caller.run_id)
            .await?;
        authorization::with_controller_authority(authority, async {
            match call {
                AgentToolCall::List(args) => {
                    args.validate().map_err(refused)?;
                    let mut page = self.list_agents(caller, args).await?;
                    let mut fields = Fields::default();
                    for entry in &mut page.agents {
                        fields.agent(&mut entry.session);
                    }
                    fields.present(&self.store).await?;
                    answer(page)
                }
                AgentToolCall::Read(mut args) => {
                    self.resolve_agent_target(caller, &mut args.session_id)
                        .await?;
                    args.validate().map_err(refused)?;
                    let mut read = self.read_agent(caller, args).await?;
                    let mut fields = Fields::default();
                    fields.add(Session, &mut read.session_id);
                    if let Some(config) = &mut read.config {
                        fields.config(config);
                    }
                    if let Some(environment) = &mut read.environment {
                        fields.environment(environment);
                    }
                    fields.present(&self.store).await?;
                    answer(read)
                }
                AgentToolCall::Configure(mut args) => {
                    self.resolve_agent_target(caller, &mut args.session_id)
                        .await?;
                    let mut fields = Fields::default();
                    fields.settings(args.environment.as_mut(), args.config.as_mut());
                    fields.resolve(&self.store).await?;
                    args.validate().map_err(refused)?;
                    let mut output = self.configure_agent(caller, args).await?;
                    output.session_id = self
                        .store
                        .resource_handle(Session, &output.session_id)
                        .await
                        .map_err(crate::model_handles::store_error)?;
                    answer(output)
                }
                AgentToolCall::UniverseList(args) => {
                    args.validate().map_err(refused)?;
                    let kind = universe_kind(args.kind);
                    let mut page = self.list_universe(caller, args).await?;
                    if let Some(kind) = kind {
                        let mut fields = Fields::default();
                        for entry in &mut page.entries {
                            fields.add(kind, &mut entry.id);
                        }
                        fields.present(&self.store).await?;
                    }
                    answer(page)
                }
                AgentToolCall::UniverseRead(mut args) => {
                    let kind = universe_kind(args.kind);
                    if let Some(kind) = kind {
                        let mut fields = Fields::default();
                        fields.add(kind, &mut args.id);
                        fields.resolve(&self.store).await?;
                    }
                    let mut output = self.read_universe(caller, args).await?;
                    let mut fields = Fields::default();
                    if let Some(kind) = kind {
                        fields.add(kind, &mut output.id);
                    } else if output.kind == UniverseKind::Profile {
                        fields.document(&mut output.value);
                    }
                    fields.present(&self.store).await?;
                    answer(output)
                }
            }
        })
        .await
    }

    // Interpret the keyword before resolution. A handle can name a different
    // session whose actual ID happens to be "self".
    async fn resolve_agent_target(
        &self,
        caller: &AgentCaller,
        id: &mut String,
    ) -> Result<(), AgentApiError> {
        if id == tools::agent_read::SELF {
            *id = caller.session_id.to_string();
        } else {
            resolve_session(Some(&self.store), id).await?;
        }
        Ok(())
    }

    /// A session that the caller sees: of its own tree, or with `reach` one that is shared with
    /// the universe.
    pub(super) async fn visible_agent(
        &self,
        caller: &SessionRecord,
        reaches_all: bool,
        id: &SessionId,
    ) -> Result<SessionRecord, AgentApiError> {
        let record = self
            .store
            .load_session(id)
            .await
            .map_err(map_session_store_error)?
            .ok_or_else(out_of_reach)?;
        if root(&record) == root(caller) {
            return Ok(record);
        }
        let shared = reaches_all
            && self
                .target_access(&ResourceRef::Session(id.to_string()))
                .await?
                .is_some_and(|access| access.audience.visibility == Visibility::Universe);
        shared.then_some(record).ok_or_else(out_of_reach)
    }

    async fn list_agents(
        &self,
        caller: &AgentCaller,
        args: AgentListArgs,
    ) -> Result<AgentListOutput, AgentApiError> {
        let own = self.load_session_record(&caller.session_id).await?;
        let trees = match args.scope {
            AgentListScope::Tree => vec![root(&own).to_string()],
            AgentListScope::All if caller.reaches_all() => Vec::new(),
            AgentListScope::All => {
                return Err(AgentApiError::rejected(
                    "your configuration only allows scope tree (agents.reach is not set)",
                ));
            }
        };
        let query = args.query.map(|query| query.to_lowercase());
        let mut cursor = args.after;
        let mut agents = Vec::new();
        for _ in 0..MAX_PAGES {
            let page = self
                .list_sessions(SessionListParams {
                    cursor,
                    limit: Some(PAGE_SIZE as u32),
                    closed: Some(false),
                    trees: trees.clone(),
                    ..Default::default()
                })
                .await?;
            cursor = page.next_cursor;
            agents.extend(
                page.sessions
                    .into_iter()
                    .filter(|session| session.id != caller.session_id.as_str())
                    .map(|session| listed_agent(session, &own))
                    .filter(|entry| matches(entry, query.as_deref())),
            );
            if cursor.is_none() || agents.len() >= PAGE_SIZE {
                break;
            }
        }
        Ok(AgentListOutput {
            agents,
            next_after: cursor,
        })
    }

    async fn read_agent(
        &self,
        caller: &AgentCaller,
        args: AgentReadArgs,
    ) -> Result<AgentReadOutput, AgentApiError> {
        let own = self.load_session_record(&caller.session_id).await?;
        let id = SessionId::new(args.session_id.clone());
        let record = if id == own.session_id {
            own
        } else {
            self.visible_agent(&own, caller.reaches_all(), &id).await?
        };
        let (entries, next_before) = self
            .agent_history(
                &record.session_id,
                args.query.as_deref(),
                args.run_id().map_err(refused)?,
                args.before,
            )
            .await?;
        let mut output = AgentReadOutput {
            session_id: record.session_id.to_string(),
            name: record.display_name.clone(),
            engine: record.engine,
            status: record.lifecycle_status,
            activity: record.activity,
            agent: record
                .origin
                .as_ref()
                .map(|origin| origin.agent.name().to_owned()),
            config_revision: None,
            config: None,
            environment: None,
            run: None,
            queued_runs: 0,
            waiting_for: Vec::new(),
            entries,
            next_before,
        };
        // One that is still opening has nothing more to show, and the next pages only go on
        // with the entries.
        if record.head.is_none() || args.before.is_some() {
            return Ok(output);
        }
        self.authorize_method(
            METHOD_SESSION_READ,
            Some(ResourceRef::Session(record.session_id.to_string())),
        )
        .await?;
        let (session, queued_runs) = match record.engine {
            SessionEngine::Core => {
                let loaded = self.load_core_state(record.clone()).await?;
                let (session, ..) = self.project_core_session_page(&loaded, 1).await?;
                (session, loaded.state.runs.queued.len())
            }
            SessionEngine::External => self.external_agent_session(&record).await?,
        };
        output.config_revision = Some(session.config_revision);
        output.agent = session
            .profile
            .map(|profile| profile.profile_id.to_string())
            .or_else(|| {
                session
                    .external
                    .as_ref()
                    .map(|external| external.agent_id.clone())
            });
        output.config = match (&session.external, session.config) {
            (Some(external), _) => Some(json!({ "options": external.options })),
            (None, config) => config.map(answer).transpose()?,
        };
        output.environment = match session.external {
            Some(external) => Some(json!({
                "environment_id": external.environment_id,
                "directory": external.directory,
            })),
            None => {
                // Report the same revision as the profile or config above, even
                // if the next run has not applied it yet.
                let environment = if session.config_status.is_some_and(|status| {
                    status.pending
                        || status.applied.is_none_or(|applied| {
                            applied.config_revision != session.config_revision
                        })
                }) {
                    let (_, chosen) = self
                        .chosen_agent_environment(&record.session_id, Some(session.config_revision))
                        .await?;
                    chosen
                } else {
                    session.active_config.and_then(|active| active.environment)
                };
                environment.map(|environment| {
                    json!({
                        "environment_id": environment.environment_id,
                        "directory": environment.directory,
                    })
                })
            }
        };
        output.run = session.active_run.map(|run| run.id);
        output.queued_runs = queued_runs;
        output.waiting_for = session
            .pending_interactions
            .iter()
            .map(waiting_for)
            .collect();
        Ok(output)
    }

    /// Entries, newest first, and where to go on. It looks through a fixed number of events.
    async fn agent_history(
        &self,
        session_id: &SessionId,
        query: Option<&str>,
        run: Option<u64>,
        before: Option<u64>,
    ) -> Result<(Vec<AgentReadEntry>, Option<u64>), AgentApiError> {
        let query = query.map(str::to_lowercase);
        let run = run.map(|run| api_run_id(RunId::new(run)));
        let most = if run.is_some() {
            RUN_ENTRY_CHARS
        } else {
            ENTRY_CHARS
        };
        let mut entries = Vec::new();
        let mut chars = 0;
        let mut before = before.filter(|before| *before > 0);
        for _ in 0..MAX_PAGES {
            let page = self
                .read_session_events(SessionEventsReadParams {
                    session_id: session_id.to_string(),
                    direction: SessionEventDirection::Backward,
                    before: before.map(|seq| EventCursor { seq }),
                    after: None,
                    limit: Some(100),
                    wait_ms: None,
                })
                .await?;
            for event in page.events.into_iter().rev() {
                before = Some(event.cursor.seq);
                let accepted = matches!(&event.kind, SessionEventKindView::RunAccepted { run_id, .. } if Some(run_id) == run.as_ref());
                for mut entry in event_entries(event).into_iter().rev() {
                    if run.is_some() && entry.run != run {
                        continue;
                    }
                    if let Some(query) = &query {
                        let Some(found) = excerpt(&entry.text, query, most) else {
                            continue;
                        };
                        entry.text = found;
                    } else {
                        entry.text = cut(&entry.text, most);
                    }
                    chars += entry.text.chars().count();
                    entries.push(entry);
                }
                if accepted {
                    // Nothing of a run is before this.
                    return Ok((entries, None));
                }
                if entries.len() >= PAGE_SIZE || chars >= MAX_ANSWER_CHARS {
                    return Ok((entries, before.filter(|seq| *seq > 1)));
                }
            }
            if page.next_cursor.is_none() {
                return Ok((entries, None));
            }
        }
        Ok((entries, before.filter(|seq| *seq > 1)))
    }

    async fn configure_agent(
        &self,
        caller: &AgentCaller,
        args: AgentConfigureArgs,
    ) -> Result<AgentConfigureOutput, AgentApiError> {
        let agents = caller.agents.clone().unwrap_or_default();
        let id = SessionId::new(args.session_id.clone());
        let target = match (id != caller.session_id).then_some(id) {
            None if agents.configure_self => self.load_session_record(&caller.session_id).await?,
            None => {
                return Err(AgentApiError::rejected(
                    "your configuration doesn't allow to change it (agents.configureSelf)",
                ));
            }
            Some(_) if !agents.configure => {
                return Err(AgentApiError::rejected(
                    "you may not configure your children (agents.configure)",
                ));
            }
            Some(id) => self
                .store
                .load_session(&id)
                .await
                .map_err(map_session_store_error)?
                .filter(|record| {
                    record
                        .origin
                        .as_ref()
                        .is_some_and(|origin| origin.parent_session_id == caller.session_id)
                })
                .ok_or_else(|| {
                    AgentApiError::rejected("you can only configure yourself and your children")
                })?,
        };
        let session_id = target.session_id.clone();
        if let Some(options) = args.options {
            if target.engine != SessionEngine::External {
                return Err(AgentApiError::rejected(
                    "only an installed agent has options. Give this one a profile or config",
                ));
            }
            return self
                .configure_installed_agent(&session_id, options, args.config_revision)
                .await;
        }
        if target.engine == SessionEngine::External {
            return Err(AgentApiError::rejected(
                "an installed agent has no profile or config, only options",
            ));
        }
        caller.check_environment(
            args.environment
                .as_ref()
                .and_then(|environment| environment.environment_id.as_deref()),
        )?;
        let (profile, config, wanted) = match (args.profile, args.config) {
            (Some(id), _) => {
                caller.check_profile(&id)?;
                let profile_id = ProfileId::try_new(id)
                    .map_err(|error| AgentApiError::invalid_request(error.to_string()))?;
                let read = self
                    .read_profile(ProfileReadParams {
                        profile_id: profile_id.clone(),
                        revision: None,
                    })
                    .await?
                    .profile;
                let profile = api::SessionProfile {
                    profile_id,
                    revision: Some(read.revision),
                    follow: false,
                };
                (Some(profile), None, read.document.config)
            }
            (None, config) => {
                let config = crate::agents::child_config(&config.unwrap_or_default())
                    .map_err(AgentApiError::invalid_request)?;
                (None, Some(config.clone()), config)
            }
        };
        if session_id == caller.session_id {
            refuse_wider_limits(&wanted, agents.limits)?;
        }
        // Keep the chosen machine, even when inherited from the former profile
        // or changed since the last run.
        let (expected_config_revision, environment) =
            if wanted.environment_use.is_none() && args.environment.is_none() {
                (args.config_revision, None)
            } else {
                // When copying the machine, guard the read and write even if the
                // caller didn't supply a revision. A concurrent move must survive.
                let (revision, chosen) = self
                    .chosen_agent_environment(&session_id, args.config_revision)
                    .await?;
                let change = args.environment.map(|environment| api::SessionEnvironment {
                    environment_id: environment.environment_id,
                    directory: environment.directory,
                });
                // A directory alone can apply to a machine supplied by the new profile.
                let environment =
                    ::profiles::resolve_environment(chosen.as_ref(), change.as_ref()).or(change);
                (Some(revision), environment)
            };
        let saved = self
            .put_session_config(api::SessionConfigPutParams {
                session_id: session_id.to_string(),
                profile,
                config,
                environment: Some(environment),
                expected_config_revision,
            })
            .await?;
        Ok(AgentConfigureOutput {
            config_revision: Some(saved.session.config_revision),
            session_id: saved.session.id,
            applies: "with the next run".to_owned(),
        })
    }

    /// Changes the named options and leaves the others as they are.
    async fn configure_installed_agent(
        &self,
        session_id: &SessionId,
        changes: BTreeMap<String, Value>,
        expected_revision: Option<u64>,
    ) -> Result<AgentConfigureOutput, AgentApiError> {
        let changes =
            crate::agents::external_options(changes).map_err(AgentApiError::invalid_request)?;
        let current = self
            .read_external_session(api::ExternalSessionReadParams {
                session_id: session_id.to_string(),
            })
            .await?;
        let mut options = current.options;
        options.extend(changes);
        self.put_external_session(api::ExternalSessionPutParams {
            session_id: session_id.to_string(),
            options,
            expected_revision: Some(expected_revision.unwrap_or(current.revision)),
        })
        .await?;
        Ok(AgentConfigureOutput {
            session_id: session_id.to_string(),
            config_revision: None,
            applies: "at once".to_owned(),
        })
    }

    async fn list_universe(
        &self,
        caller: &AgentCaller,
        args: UniverseListArgs,
    ) -> Result<UniverseListOutput, AgentApiError> {
        let (allowed, found) = match args.operation {
            Some(operation) => {
                let allowed = caller.callable_models()?;
                let found = self.callable_models(&allowed, operation).await?;
                (allowed, found)
            }
            None => (
                caller.lookup(args.kind)?,
                self.universe_entries(args.kind).await?,
            ),
        };
        let query = args.query.map(|query| query.to_lowercase());
        let mut entries: Vec<_> = found
            .into_iter()
            .filter(|entry| {
                allowed.contains(&entry.id)
                    && args.after.as_ref().is_none_or(|after| entry.id > *after)
                    && query.as_deref().is_none_or(|query| {
                        [
                            Some(&entry.id),
                            entry.name.as_ref(),
                            entry.description.as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        .any(|text| text.to_lowercase().contains(query))
                    })
            })
            .collect();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let more = entries.len() > PAGE_SIZE;
        entries.truncate(PAGE_SIZE);
        Ok(UniverseListOutput {
            next_after: entries
                .last()
                .filter(|_| more)
                .map(|entry| entry.id.clone()),
            entries,
        })
    }

    async fn universe_entries(
        &self,
        kind: UniverseKind,
    ) -> Result<Vec<UniverseEntry>, AgentApiError> {
        let mut entries = Vec::new();
        match kind {
            UniverseKind::Environment => {
                let mut after = None;
                loop {
                    let page = self
                        .list_environments(EnvironmentListParams {
                            limit: Some(500),
                            after,
                            ..Default::default()
                        })
                        .await?;
                    entries.extend(page.environments.into_iter().map(|environment| {
                        UniverseEntry {
                            id: environment.environment_id.to_string(),
                            name: environment.display_name,
                            description: None,
                            details: Some(word(environment.status)),
                        }
                    }));
                    after = page.next_after;
                    if after.is_none() {
                        break;
                    }
                }
            }
            UniverseKind::Profile => {
                let listed = self.list_profiles(api::ProfileListParams {}).await?;
                entries.extend(listed.profiles.into_iter().map(|profile| UniverseEntry {
                    id: profile.profile_id.to_string(),
                    name: profile.display_name,
                    description: profile.description,
                    details: None,
                }));
            }
            UniverseKind::McpServer => {
                let listed = self
                    .list_mcp_servers(api::McpServerListParams { status: None })
                    .await?;
                entries.extend(listed.servers.into_iter().map(|server| UniverseEntry {
                    id: server.server_id,
                    name: server.display_name,
                    description: server.description,
                    details: Some(word(server.status)),
                }));
            }
            UniverseKind::Workspace => {
                let listed = self
                    .list_vfs_workspaces(api::VfsWorkspaceListParams {})
                    .await?;
                entries.extend(
                    listed
                        .workspaces
                        .into_iter()
                        .map(|workspace| UniverseEntry {
                            id: workspace.workspace_id,
                            name: workspace.display_name,
                            description: None,
                            details: Some(format!("{} files", workspace.files)),
                        }),
                );
            }
            UniverseKind::Model => {
                let listed = self
                    .list_models(api::ModelListParams {
                        selectable_only: true,
                        ..Default::default()
                    })
                    .await?;
                entries.extend(listed.models.into_iter().map(model_entry));
            }
        }
        Ok(entries)
    }

    async fn read_universe(
        &self,
        caller: &AgentCaller,
        args: UniverseReadArgs,
    ) -> Result<UniverseReadOutput, AgentApiError> {
        let UniverseReadArgs { kind, id } = args;
        // For a model, it depends on the use what the caller may see.
        if kind != UniverseKind::Model && !caller.lookup(kind)?.contains(&id) {
            return Err(AgentApiError::rejected(format!(
                "that {} is not on the list in your configuration",
                word(kind).replace('_', " ")
            )));
        }
        let value = match kind {
            UniverseKind::Environment => {
                let environment = self
                    .read_environment(EnvironmentReadParams {
                        environment_id: id.clone(),
                    })
                    .await?
                    .environment;
                // Asking a machine that sleeps would wake it.
                let installed = if environment.status == api::EnvironmentStatusView::Ready {
                    let asked = self.list_environment_agents(EnvironmentAgentListParams {
                        environment_id: id.clone(),
                    });
                    match tokio::time::timeout(Duration::from_secs(5), asked).await {
                        Ok(Ok(listed)) => Some(listed.agents),
                        _ => None,
                    }
                } else {
                    None
                };
                json!({
                    "name": environment.display_name,
                    "status": environment.status,
                    "status_message": environment.state_message,
                    "os": environment.os,
                    "metadata": environment.metadata,
                    "installed_agents": match installed {
                        Some(agents) => agents
                            .into_iter()
                            .map(|agent| agent.agent_id)
                            .collect::<Vec<_>>()
                            .into(),
                        None => json!("unknown"),
                    },
                })
            }
            UniverseKind::Profile => {
                let profile_id = ProfileId::try_new(id.clone())
                    .map_err(|error| AgentApiError::invalid_request(error.to_string()))?;
                let profile = self
                    .read_profile(ProfileReadParams {
                        profile_id,
                        revision: None,
                    })
                    .await?
                    .profile;
                json!({
                    "name": profile.display_name,
                    "description": profile.description,
                    "revision": profile.revision,
                    "config": profile.document.config,
                    "environment": profile.document.environment.map(|environment| json!({
                        "environment_id": environment.environment_id,
                        "directory": environment.directory,
                    })),
                })
            }
            UniverseKind::McpServer => {
                let server = self
                    .read_mcp_server(api::McpServerReadParams {
                        server_id: id.clone(),
                    })
                    .await?
                    .server;
                json!({
                    "name": server.display_name,
                    "description": server.description,
                    "status": server.status,
                    "allowed_tools": server.allowed_tools,
                    "approval": server.approval,
                })
            }
            UniverseKind::Workspace => {
                let workspace = self
                    .read_vfs_workspace(api::VfsWorkspaceReadParams {
                        workspace_id: id.clone(),
                    })
                    .await?
                    .workspace;
                json!({
                    "name": workspace.display_name,
                    "revision": workspace.revision,
                    "files": workspace.files,
                    "bytes": workspace.bytes,
                    "updated_at_ms": workspace.updated_at_ms,
                })
            }
            UniverseKind::Model => self.read_model_for(caller, &id).await?,
        };
        Ok(UniverseReadOutput { kind, id, value })
    }
}

fn refused(error: tools::ToolError) -> AgentApiError {
    AgentApiError::invalid_request(error.to_string())
}

/// How a plain enum is spelled on the wire.
pub(super) fn word(value: impl serde::Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(word)) => word,
        _ => "unknown".to_owned(),
    }
}

/// An agent can't raise the limits that it works under. For a child, those that it started
/// with count anyway.
fn refuse_wider_limits(
    wanted: &api::AgentConfig,
    own: harness::SubagentLimits,
) -> Result<(), AgentApiError> {
    let Some(agents) = &wanted.agents else {
        return Ok(());
    };
    let limits = api_config::agent_limits(agents);
    if limits.attenuated_by(own) == limits {
        return Ok(());
    }
    Err(AgentApiError::rejected(format!(
        "you can't raise your own limits. The highest are maxDepth {}, maxConcurrent {}{}",
        own.max_depth,
        own.max_concurrent,
        own.run_timeout_ms
            .map_or_else(String::new, |most| format!(", runTimeoutMs {most}"))
    )))
}

fn listed_agent(session: api::SessionSummaryView, own: &SessionRecord) -> AgentListEntry {
    let parent = own.origin.as_ref().map(|origin| &origin.parent_session_id);
    let its_parent = session
        .origin
        .as_ref()
        .map(|origin| origin.parent_session_id.as_str());
    let its_root = session
        .origin
        .as_ref()
        .map_or(session.id.as_str(), |origin| {
            origin.root_session_id.as_str()
        });
    let relation = if parent.is_some_and(|parent| parent.as_str() == session.id) {
        AgentRelation::Parent
    } else if its_parent == Some(own.session_id.as_str()) {
        AgentRelation::Child
    } else if parent.is_some() && its_parent == parent.map(|parent| parent.as_str()) {
        AgentRelation::Sibling
    } else if its_root == root(own).as_str() {
        AgentRelation::Tree
    } else {
        AgentRelation::Other
    };
    let details = session.details;
    AgentListEntry {
        session: AgentDirectoryEntry {
            session_id: session.id,
            relation,
            engine: if details.external_agent_id.is_some() {
                SessionEngine::External
            } else {
                SessionEngine::Core
            },
            agent: details.external_agent_id.or_else(|| {
                details
                    .profile
                    .map(|profile| profile.profile_id.to_string())
            }),
            environment_id: details.environment_id,
            label: session
                .display_name
                .map(|name| bounded_label(&name).into_owned()),
            label_source: session.display_name_source.map(|source| match source {
                api::DisplayNameSource::User => harness::storage::DisplayNameSource::User,
                api::DisplayNameSource::Agent => harness::storage::DisplayNameSource::Agent,
                api::DisplayNameSource::System => harness::storage::DisplayNameSource::System,
            }),
        },
        activity: match session.activity {
            api::SessionActivity::Idle => harness::storage::SessionActivity::Idle,
            api::SessionActivity::Working => harness::storage::SessionActivity::Working,
            api::SessionActivity::Waiting => harness::storage::SessionActivity::Waiting,
        },
    }
}

fn matches(entry: &AgentListEntry, query: Option<&str>) -> bool {
    let Some(query) = query else {
        return true;
    };
    let session = &entry.session;
    [
        Some(&session.session_id),
        session.label.as_ref(),
        session.agent.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|text| text.to_lowercase().contains(query))
}

fn waiting_for(interaction: &api::InteractionView) -> String {
    match &interaction.subject {
        api::InteractionSubjectView::ExternalAgent { title, .. } => {
            format!("permission of a person: {title}")
        }
        api::InteractionSubjectView::McpToolCall {
            server_label,
            tool_name,
            ..
        } => format!("approval of a person: {tool_name} of {server_label}"),
        api::InteractionSubjectView::Question { message } => {
            format!("answer of a person: {message}")
        }
    }
}

/// What an event adds to a conversation, oldest first. Most add nothing.
fn event_entries(event: SessionEventView) -> Vec<AgentReadEntry> {
    let joined = event.joins.run_id;
    let line = |run: String, kind: &str, text: String| {
        vec![AgentReadEntry {
            run: Some(run),
            kind: kind.to_owned(),
            text,
        }]
    };
    match event.kind {
        SessionEventKindView::ContextEntriesApplied { entries, .. }
        | SessionEventKindView::ExternalEntriesCommitted { entries } => entries
            .into_iter()
            .filter_map(|entry| context_entry(entry, joined.as_ref()))
            .collect(),
        SessionEventKindView::ExternalAgentMessageAccepted { entry } => {
            context_entry(*entry, joined.as_ref()).into_iter().collect()
        }
        SessionEventKindView::ToolBatchStarted { run_id, calls, .. } => calls
            .into_iter()
            .map(|call| AgentReadEntry {
                run: Some(run_id.clone()),
                kind: "tool".to_owned(),
                text: tool_line(&call.tool_name, call.display.as_ref()),
            })
            .collect(),
        SessionEventKindView::InteractionRequested {
            run_id,
            interaction,
        } => line(run_id, "waiting", waiting_for(&interaction)),
        SessionEventKindView::RunCompleted { run_id, .. } => {
            line(run_id, "run", "completed".to_owned())
        }
        SessionEventKindView::RunFailed {
            run_id, message, ..
        } => line(run_id, "run", format!("failed: {message}")),
        SessionEventKindView::RunCancelled { run_id, .. } => {
            line(run_id, "run", "cancelled".to_owned())
        }
        _ => Vec::new(),
    }
}

fn context_entry(
    entry: api::ContextEntryView,
    joined: Option<&api::RunId>,
) -> Option<AgentReadEntry> {
    use api::{ContextEntryKindView as Kind, ContextEntrySourceView as Source};
    let run = match &entry.source {
        Some(
            Source::RunInput { run_id, .. }
            | Source::Steering { run_id, .. }
            | Source::AssistantOutput { run_id, .. }
            | Source::InteractionResponse { run_id, .. }
            | Source::Tool { run_id, .. }
            | Source::Reasoning { run_id, .. }
            | Source::ExternalAgent { run_id },
        ) => Some(run_id.clone()),
        _ => joined.cloned(),
    };
    let (kind, text) = match &entry.kind {
        Kind::Message { role } => {
            let kind = match role {
                api::ContextMessageRoleView::User => "user",
                api::ContextMessageRoleView::Assistant => "assistant",
            };
            (kind, entry.text.or(entry.preview)?)
        }
        // Tools that ran elsewhere. For all others, their batch has one line each.
        Kind::ToolCall { .. } | Kind::ProviderOpaque => {
            let display = entry.display.as_ref()?;
            (
                "tool",
                tool_line(&display.tool_name, Some(&display.summary)),
            )
        }
        _ => return None,
    };
    (!text.trim().is_empty()).then(|| AgentReadEntry {
        run,
        kind: kind.to_owned(),
        text,
    })
}

fn tool_line(name: &str, display: Option<&api::ToolCallDisplayView>) -> String {
    let Some(display) = display else {
        return name.to_owned();
    };
    let mut line = format!("{name}: {}", display.verb);
    for part in [&display.target, &display.detail].into_iter().flatten() {
        line.push(' ');
        line.push_str(part);
    }
    line
}

fn cut(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        None => text.to_owned(),
        Some((end, _)) => format!("{}… (cut, read the run for more)", &text[..end]),
    }
}

/// `most` characters of the text around the first match.
fn excerpt(text: &str, query: &str, most: usize) -> Option<String> {
    let lower = text.to_lowercase();
    let at = lower[..lower.find(query)?].chars().count();
    let length = text.chars().count();
    if length <= most {
        return Some(text.to_owned());
    }
    let start = at.saturating_sub(most / 2).min(length - most);
    let shown: String = text.chars().skip(start).take(most).collect();
    let before = if start > 0 { "…" } else { "" };
    let after = if start + most < length { "…" } else { "" };
    Some(format!("{before}{shown}{after}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(config: Value, environment: Option<&str>) -> AgentCaller {
        #[derive(serde::Deserialize)]
        struct Policies {
            agents: Option<AgentsConfig>,
            universe: Option<UniverseConfig>,
            #[serde(default)]
            models: Selection,
        }
        let policies: Policies = serde_json::from_value(config).unwrap();
        AgentCaller {
            session_id: SessionId::new("caller"),
            run_id: RunId::new(1),
            agents: policies.agents,
            universe: policies.universe,
            models: policies.models,
            environment: environment.map(|id| SessionEnvironment {
                environment_id: id.to_owned(),
                directory: None,
            }),
        }
    }

    #[test]
    fn an_agent_chooses_what_is_listed_and_its_own_machine() {
        let nobody = caller(json!({}), Some("own"));
        nobody.check_environment(Some("own")).unwrap();
        nobody.check_environment(None).unwrap();
        assert!(nobody.check_environment(Some("other")).is_err());
        assert!(nobody.check_profile("coder").is_err());
        for kind in [UniverseKind::Environment, UniverseKind::Model] {
            assert!(nobody.lookup(kind).is_err());
        }

        let some = caller(
            json!({
                "agents": {"profiles": ["coder"]},
                "universe": {"environments": ["build"]},
            }),
            Some("own"),
        );
        some.check_environment(Some("build")).unwrap();
        some.check_profile("coder").unwrap();
        let refusal = some.check_profile("admin").unwrap_err().message;
        assert!(refusal.contains("Allowed: coder"), "{refusal}");
        let environments = some.lookup(UniverseKind::Environment).unwrap();
        assert!(environments.contains("own") && !environments.contains("other"));
        assert!(some.lookup(UniverseKind::Workspace).is_err());

        let all = caller(
            json!({
                "agents": {"profiles": "all", "configure": true},
                "universe": {"environments": "all"},
            }),
            None,
        );
        all.check_environment(Some("any")).unwrap();
        all.check_profile("any").unwrap();
        assert_eq!(all.lookup(UniverseKind::Model).unwrap(), Selection::ALL);
    }

    #[test]
    fn models_are_looked_up_for_a_configuration_or_for_a_call() {
        let nobody = caller(json!({}), None);
        assert!(nobody.lookup(UniverseKind::Model).is_err());
        assert!(nobody.callable_models().is_err());

        let asks = caller(json!({ "models": ["a/openai:images/b"] }), None);
        let refusal = asks.lookup(UniverseKind::Model).unwrap_err().message;
        assert!(refusal.contains("name an operation"), "{refusal}");
        assert!(
            asks.callable_models()
                .unwrap()
                .contains("a/openai:images/b")
        );

        let configures = caller(json!({ "agents": { "configure_self": true } }), None);
        assert_eq!(
            configures.lookup(UniverseKind::Model).unwrap(),
            Selection::ALL
        );
        assert!(configures.callable_models().is_err());
    }

    #[test]
    fn a_start_picks_what_is_listed_and_falls_back_to_the_machine_of_the_caller() {
        let start = |caller: &AgentCaller, args: Value| {
            caller.start_target(&serde_json::from_value(args).unwrap())
        };
        let mut parent = caller(
            json!({
                "agents": {"profiles": ["coder"], "installed": ["codex"], "configure": true},
                "universe": {"environments": ["build"]},
            }),
            Some("own"),
        );
        parent.environment.as_mut().unwrap().directory = Some("/srv".into());
        let external = |environment_id: &str, directory: Option<&str>| SubagentTarget::External {
            external: harness::SubagentExternalConfig {
                environment_id: environment_id.into(),
                agent_id: "codex".into(),
            },
            directory: directory.map(str::to_owned),
        };
        assert_eq!(
            start(&parent, json!({"input": "x", "installed_agent": "codex"})).unwrap(),
            external("own", Some("/srv"))
        );
        // The directory of the caller says nothing about another machine.
        assert_eq!(
            start(&parent, json!({"input": "x", "installed_agent": "codex", "environment": {"environment_id": "build"}})).unwrap(),
            external("build", None)
        );
        let SubagentTarget::Config { environment } = start(
            &parent,
            json!({"input": "x", "config": {"environmentUse": {"access": "read"}}, "environment": {"directory": "shop"}}),
        )
        .unwrap() else {
            panic!("expected a configuration");
        };
        assert_eq!(environment.unwrap().directory.as_deref(), Some("shop"));
        assert_eq!(
            start(&parent, json!({"input": "x", "config": {}})).unwrap(),
            SubagentTarget::Config { environment: None }
        );
        for (args, reason) in [
            (json!({"profile": "admin"}), "agents.profiles"),
            (json!({"installed_agent": "other"}), "agents.installed"),
            (
                json!({"profile": "coder", "environment": {"environment_id": "prod"}}),
                "universe.environments",
            ),
            (json!({"config": {"tools": {"timers": 3}}}), "config.tools"),
            (json!({"config": {"tool": {}}}), "config has no tool"),
            (
                json!({"config": {}, "environment": {"directory": "shop"}}),
                "environmentUse",
            ),
        ] {
            let mut args = args;
            args["input"] = "x".into();
            let refusal = start(&parent, args).unwrap_err().message;
            assert!(refusal.contains(reason), "{refusal}");
        }
        parent.agents.as_mut().unwrap().configure = false;
        let refusal = start(&parent, json!({"input": "x", "config": {}})).unwrap_err();
        assert!(refusal.message.contains("agents.configure"));
        parent.environment = None;
        assert!(start(&parent, json!({"input": "x", "installed_agent": "codex"})).is_err());
    }

    #[test]
    fn an_agent_cannot_raise_its_own_limits() {
        let own = harness::SubagentLimits {
            max_depth: 1,
            max_concurrent: 2,
            run_timeout_ms: Some(1_000),
        };
        let check = |agents: Value| {
            let config = serde_json::from_value(json!({ "agents": agents })).unwrap();
            refuse_wider_limits(&config, own).is_ok()
        };
        assert!(check(
            json!({"maxDepth": 1, "maxConcurrent": 1, "runTimeoutMs": 1000})
        ));
        assert!(!check(
            json!({"maxDepth": 2, "maxConcurrent": 1, "runTimeoutMs": 1000})
        ));
        assert!(!check(json!({"maxDepth": 1, "maxConcurrent": 1})));
        refuse_wider_limits(&Default::default(), own).unwrap();
    }

    #[test]
    fn a_match_is_shown_with_what_is_around_it() {
        let text = format!("{}Deadline is Friday{}", "ä".repeat(50), "ö".repeat(50));
        let found = excerpt(&text, "deadline", 30).unwrap();
        assert!(found.contains("Deadline"), "{found}");
        assert!(found.starts_with('…') && found.ends_with('…'));
        assert_eq!(excerpt("short", "SHORT", 30), None);
        assert_eq!(excerpt("Short", "short", 30).as_deref(), Some("Short"));
        assert_eq!(excerpt("short", "long", 30), None);
        assert!(cut(&text, 10).starts_with(&"ä".repeat(10)));
    }
}
