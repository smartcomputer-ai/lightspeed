//! What somebody chose for a session, namely a profile or a configuration of its own and where
//! it works, and the active configuration that it comes to. The same rules hold when somebody
//! saves the choice and when a run that starts takes up a change.
use super::api_config::{session_config_from_api, validate_reasoning_effort};
use super::session_preparation::SessionPreparationService;
use super::*;
use ::profiles::{
    NewSessionConfig, ProfileStore as _, SessionConfigError, SessionConfigRecord,
    SessionConfigStore as _, SessionSource, WantedRevisions, resolve_config,
    validate_environment_choice,
};
use api_projection::ChosenConfig;
use temporal_workflow::{SessionToolsetPreparation, SessionToolsetSource, StartedRun};

/// The active configuration that a choice comes to, and all that belongs to it.
#[derive(Clone, Debug)]
pub(crate) struct SessionConfiguration {
    pub(crate) config: SessionConfig,
    pub(crate) instructions: Option<String>,
    pub(crate) origin: harness::ConfigOrigin,
}

/// What a run finds when something newer was chosen for its session, or its profile has a new
/// revision.
pub(crate) enum NewerConfig {
    Fits {
        next: Box<SessionConfiguration>,
        /// The tools of the new configuration.
        toolset: Box<SessionToolsetPreparation>,
    },
    Refused {
        origin: harness::ConfigOrigin,
        message: String,
    },
}

/// What was chosen for a session that is about to start, and the document of its profile.
pub(super) struct StartConfig {
    pub(super) chosen: NewSessionConfig,
    pub(super) profile: Option<api::ProfileDocument>,
}

/// The configuration of a session, or of one revision of its profile.
struct ConfigDocument {
    config: api::AgentConfig,
    /// The environment of the profile.
    environment: Option<api::SessionEnvironment>,
    revision: Option<u64>,
}

fn wanted_origin(wanted: WantedRevisions) -> harness::ConfigOrigin {
    harness::ConfigOrigin {
        config_revision: wanted.config_revision,
        profile_id: wanted.profile_id.map(|id| id.as_str().to_owned()),
        profile_revision: wanted.profile_revision,
    }
}

fn with_config(source: &SessionToolsetSource, config: &SessionConfig) -> SessionToolsetSource {
    SessionToolsetSource {
        config: config.clone(),
        ..source.clone()
    }
}

pub(crate) fn map_session_config_error(error: SessionConfigError) -> AgentApiError {
    let message = error.to_string();
    match error {
        SessionConfigError::NotFound { .. } => AgentApiError::not_found(message),
        SessionConfigError::Closed { .. } => AgentApiError::rejected(message),
        SessionConfigError::RevisionConflict { .. } => AgentApiError::conflict(message),
        SessionConfigError::Store { .. } => AgentApiError::internal(message),
    }
}

impl SessionPreparationService {
    /// `followed` is the revision to take for a session that follows its profile. Without
    /// one, it is the current one.
    async fn config_document(
        &self,
        source: &SessionSource,
        followed: Option<u64>,
    ) -> Result<ConfigDocument, AgentApiError> {
        let (profile_id, revision) = match source {
            SessionSource::Config { config } => {
                return Ok(ConfigDocument {
                    config: config.as_ref().clone(),
                    environment: None,
                    revision: None,
                });
            }
            SessionSource::Profile {
                profile_id,
                revision,
            } => (profile_id, revision.or(followed)),
        };
        let read = match revision {
            Some(revision) => {
                self.store
                    .read_agent_profile_revision(profile_id, revision)
                    .await
            }
            None => self.store.read_agent_profile(profile_id).await,
        };
        let profile = read.map_err(profiles::map_profile_error)?;
        Ok(ConfigDocument {
            config: profile.document.config,
            environment: profile.document.environment,
            revision: Some(profile.revision),
        })
    }

    /// `config_revision` is the revision of the session's own row.
    pub(super) async fn configuration(
        &self,
        config_revision: u64,
        source: &SessionSource,
        environment: Option<&api::SessionEnvironment>,
        model: &ModelConfig,
        followed: Option<u64>,
    ) -> Result<SessionConfiguration, AgentApiError> {
        let document = self.config_document(source, followed).await?;
        let resolved = resolve_config(
            &document.config,
            document.environment.as_ref(),
            environment,
            model,
        )
        .map_err(profiles::map_profile_error)?;
        Ok(SessionConfiguration {
            config: session_config_from_api(resolved.config)?,
            instructions: resolved.instructions,
            origin: harness::ConfigOrigin {
                config_revision,
                profile_id: source
                    .session_profile()
                    .map(|profile| profile.profile_id.as_str().to_owned()),
                profile_revision: document.revision,
            },
        })
    }

    async fn configuration_of(
        &self,
        record: &SessionConfigRecord,
        followed: Option<u64>,
    ) -> Result<SessionConfiguration, AgentApiError> {
        self.configuration(
            record.revision,
            &record.source,
            record.environment.as_ref(),
            &record.model,
            followed,
        )
        .await
    }

    /// Whether a session can use `config`. `held` is what it has now: the state of a
    /// machine, a server or a model that stays says nothing about the change. `named` if
    /// the caller chose what is in it and can still correct it. A server that a profile
    /// brings and that is not usable is left out of the runs instead.
    pub(super) async fn validate_configuration(
        &self,
        config: &SessionConfig,
        held: Option<&SessionConfig>,
        named: bool,
    ) -> Result<(), AgentApiError> {
        config
            .validate()
            .map_err(|error| AgentApiError::invalid_request(error.message()))?;
        let effort = config.options.reasoning_effort.as_deref();
        match &self.model_discovery {
            Some(discovery) if held.is_some_and(|held| held.model == config.model) => {
                discovery.validate_effort(&config.model, effort).await?;
            }
            Some(discovery) => discovery.admit(&config.model, effort).await?,
            None => {
                if let Some(effort) = effort {
                    validate_reasoning_effort(&config.model.api_kind, effort)?;
                }
            }
        }
        authorization::require_resources(
            &store_pg::PgAccessStore::new(self.store.pool().clone()),
            self.store.config().universe_id,
            &temporal_workflow::attached_resources(config),
        )
        .await?;
        let held_machine = held.and_then(|held| held.environment.as_ref());
        if let Some(environment) = &config.environment
            && held_machine.is_none_or(|held| held.environment_id != environment.environment_id)
        {
            self.validate_chosen_machine(&environment.id()).await?;
        }
        self.validate_attached_workspaces(config).await?;
        // Also finds servers that can't be used together.
        let inventory = self.mcp_inventory(config).await?;
        let refused = inventory.unavailable.into_iter().find(|server| {
            named && !held.is_some_and(|held| held.mcp_servers.contains(&server.server_id))
        });
        refused.map_or(Ok(()), |refused| Err(refused.error))
    }

    /// One that is closed or has failed is a bad choice. It may still be starting, asleep or
    /// away.
    async fn validate_chosen_machine(
        &self,
        environment_id: &harness::EnvironmentId,
    ) -> Result<(), AgentApiError> {
        crate::environments::resolver::EnvironmentResolver::from_pg_store(self.store.clone())
            .selectable(environment_id)
            .await
            .map(|_| ())
            .map_err(environments::map_environment_resolve_error)
            .map_err(|error| match error.kind {
                AgentApiErrorKind::NotFound | AgentApiErrorKind::Rejected => {
                    AgentApiError::invalid_request(format!(
                        "environment {environment_id} cannot be used: {}",
                        error.message
                    ))
                }
                _ => error,
            })
    }

    /// What a run that starts finds newer than what its session has. Without a change, this
    /// is one query, and no document is loaded. What was refused before is looked at again
    /// with every run, because what was in the way may be gone.
    pub(crate) async fn newer_config(
        &self,
        session_id: &SessionId,
        source: &SessionToolsetSource,
        run: &StartedRun,
    ) -> Result<Option<NewerConfig>, AgentApiError> {
        loop {
            let wanted = self
                .store
                .wanted_revisions(session_id)
                .await
                .map_err(map_session_config_error)?
                .map(wanted_origin);
            if wanted.is_none() || wanted == run.applied {
                return Ok(None);
            }
            let record = self
                .store
                .read_session_config(session_id)
                .await
                .map_err(map_session_config_error)?;
            let Some((wanted, record)) = wanted.zip(record) else {
                return Ok(None);
            };
            if record.revision != wanted.config_revision {
                // Saved again between the two reads.
                continue;
            }
            let fits = async {
                let next = self
                    .configuration_of(&record, wanted.profile_revision)
                    .await?;
                self.validate_configuration(&next.config, Some(&source.config), false)
                    .await?;
                // A run that has begun with a model that is not allowed would fail, and so
                // would each one after it. Ask the provider before the session takes it.
                if next.config.model != source.config.model
                    && let Some(discovery) = &self.model_discovery
                {
                    discovery
                        .model_facts(&next.config.model, FactsLookup::Fetch)
                        .await?;
                }
                let toolset = self
                    .prepare_toolset(session_id, with_config(source, &next.config))
                    .await?;
                Ok::<_, AgentApiError>((next, toolset))
            };
            return match fits.await {
                Ok((next, toolset)) => Ok(Some(NewerConfig::Fits {
                    next: Box::new(next),
                    toolset: Box::new(toolset),
                })),
                // The lookup broke, which says nothing about the configuration.
                Err(error) if error.kind == AgentApiErrorKind::Internal => Err(error),
                Err(error) => Ok(Some(NewerConfig::Refused {
                    origin: wanted,
                    message: error.message,
                })),
            };
        }
    }
}

/// What an open session has now.
struct CurrentConfig {
    session_id: SessionId,
    loaded: LoadedSession,
    record: SessionConfigRecord,
    /// The revision that the session follows its profile to. A deleted profile still has it.
    profile_revision: Option<u64>,
}

impl GatewayAgentApi {
    /// What a session starts with. With neither a profile nor a configuration, that is an empty
    /// configuration.
    pub(super) async fn start_config(
        &self,
        profile: Option<api::SessionProfile>,
        config: Option<api::AgentConfig>,
        environment: Option<api::SessionEnvironment>,
    ) -> Result<StartConfig, AgentApiError> {
        let (source, profile, config) = match (profile, config) {
            (Some(_), Some(_)) => {
                return Err(AgentApiError::invalid_request(
                    "a session has a profile or a configuration of its own, not both",
                ));
            }
            (Some(profile), None) => {
                let read = self
                    .store
                    .read_session_profile(&profile)
                    .await
                    .map_err(profiles::map_profile_error)?;
                let source = SessionSource::profile(&profile, &read);
                let config = read.document.config.clone();
                (source, Some(read.document), config)
            }
            (None, config) => {
                let config = config.unwrap_or_default();
                (SessionSource::config(config.clone()), None, config)
            }
        };
        if let Some(environment) = &environment {
            validate_environment_choice(&config, environment)
                .map_err(profiles::map_profile_error)?;
        }
        let explicit = config.model.as_ref().map(api::AgentModel::route);
        let model = model_defaults::creation_model(explicit, async {
            self.store
                .read_model_defaults()
                .await
                .map_err(model_defaults::map_store_error)
        })
        .await?;
        Ok(StartConfig {
            chosen: NewSessionConfig {
                source,
                environment,
                model,
            },
            profile,
        })
    }

    /// What is chosen for a session whose row is written before it starts.
    pub(crate) async fn new_session_config(
        &self,
        profile: Option<api::SessionProfile>,
        config: Option<api::AgentConfig>,
        environment: Option<api::SessionEnvironment>,
    ) -> Result<NewSessionConfig, AgentApiError> {
        Ok(self
            .start_config(profile, config, environment)
            .await?
            .chosen)
    }

    pub(super) async fn put_session_config_record(
        &self,
        params: api::SessionConfigPutParams,
    ) -> Result<api::SessionConfigPutResponse, AgentApiError> {
        let current = self.current_config(params.session_id).await?;
        let (source, config, profile_revision, named) = match (params.profile, params.config) {
            (Some(profile), None) => {
                let read = self.profile_for(&current, &profile).await?;
                (
                    SessionSource::profile(&profile, &read),
                    read.document.config,
                    Some(read.revision),
                    false,
                )
            }
            (None, Some(config)) => (SessionSource::config(config.clone()), config, None, true),
            _ => {
                return Err(AgentApiError::invalid_request(
                    "exactly one of profile and config is required",
                ));
            }
        };
        if let Some(Some(environment)) = &params.environment {
            validate_environment_choice(&config, environment)
                .map_err(profiles::map_profile_error)?;
        }
        let next = SessionConfigRecord {
            source: source.clone(),
            environment: match &params.environment {
                Some(environment) => environment.clone(),
                None => current.record.environment.clone(),
            },
            ..current.record.clone()
        };
        self.validate_config_change(&current, &next, profile_revision, named)
            .await?;
        let saved = self
            .store
            .put_session_source(
                &current.session_id,
                source,
                params.environment,
                params.expected_config_revision,
                now_ms()?,
            )
            .await
            .map_err(map_session_config_error)?;
        Ok(api::SessionConfigPutResponse {
            session: session_mutation_view(&current.loaded, saved.revision),
        })
    }

    pub(super) async fn put_session_environment_record(
        &self,
        params: api::SessionEnvironmentPutParams,
    ) -> Result<api::SessionEnvironmentPutResponse, AgentApiError> {
        let current = self.current_config(params.session_id).await?;
        let next = SessionConfigRecord {
            environment: params.environment.clone(),
            ..current.record.clone()
        };
        let fits = async {
            if let Some(environment) = &params.environment {
                let document = self
                    .preparation_service()
                    .config_document(&current.record.source, current.profile_revision)
                    .await?;
                validate_environment_choice(&document.config, environment)
                    .map_err(profiles::map_profile_error)?;
            }
            self.validate_config_change(&current, &next, current.profile_revision, true)
                .await
        };
        if let Err(error) = fits.await {
            return Err(self.config_in_the_way(&current).await?.unwrap_or(error));
        }
        let saved = self
            .store
            .put_session_environment(
                &current.session_id,
                params.environment,
                params.expected_config_revision,
                now_ms()?,
            )
            .await
            .map_err(map_session_config_error)?;
        Ok(api::SessionEnvironmentPutResponse {
            session: session_mutation_view(&current.loaded, saved.revision),
        })
    }

    async fn current_config(&self, session_id: String) -> Result<CurrentConfig, AgentApiError> {
        let session_id = SessionId::try_new(session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let session = self.load_session_record(&session_id).await?;
        if session.engine == harness::storage::SessionEngine::External {
            return Err(AgentApiError::new(
                AgentApiErrorKind::SessionCapabilityUnavailable,
                "an external agent has options of its own: use session/external/put",
            ));
        }
        if session.lifecycle_status == harness::storage::SessionLifecycleStatus::Closed {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        let wanted = self
            .store
            .wanted_revisions(&session_id)
            .await
            .map_err(map_session_config_error)?;
        let record = self
            .store
            .read_session_config(&session_id)
            .await
            .map_err(map_session_config_error)?
            .ok_or_else(|| {
                AgentApiError::internal(format!("session {session_id} has no config"))
            })?;
        Ok(CurrentConfig {
            loaded: self.load_core_state(session).await?,
            session_id,
            record,
            profile_revision: wanted.and_then(|wanted| wanted.profile_revision),
        })
    }

    /// The revision that `profile` names, for an open session. One that uses the profile
    /// already may take any revision of it, also after the profile was deleted. It can't
    /// follow it any more.
    async fn profile_for(
        &self,
        current: &CurrentConfig,
        profile: &api::SessionProfile,
    ) -> Result<api::AgentProfile, AgentApiError> {
        ::profiles::validate_session_profile(profile).map_err(profiles::map_profile_error)?;
        let used = current.record.source.session_profile();
        let read = match profile.revision {
            Some(revision) if used.is_some_and(|used| used.profile_id == profile.profile_id) => {
                self.store
                    .read_agent_profile_revision(&profile.profile_id, revision)
                    .await
            }
            _ => self.store.read_session_profile(profile).await,
        };
        read.map_err(profiles::map_profile_error)
    }

    /// Checks what the next run would check, against what the session is configured with.
    async fn validate_config_change(
        &self,
        current: &CurrentConfig,
        next: &SessionConfigRecord,
        profile_revision: Option<u64>,
        named: bool,
    ) -> Result<(), AgentApiError> {
        let service = self.preparation_service();
        let next = service.configuration_of(next, profile_revision).await?;
        let source = SessionToolsetSource::from_state(&current.loaded.state);
        let held = source.as_ref().map(|source| &source.config);
        service
            .validate_configuration(&next.config, held, named)
            .await?;
        // A session that has not opened yet has no tools that could be in the way.
        if let Some(source) = &source {
            service
                .prepare_toolset(&current.session_id, with_config(source, &next.config))
                .await?;
        }
        Ok(())
    }

    /// Why no environment can be chosen: the profile or configuration itself does not fit the
    /// session, also on the machine that it is on.
    async fn config_in_the_way(
        &self,
        current: &CurrentConfig,
    ) -> Result<Option<AgentApiError>, AgentApiError> {
        let config = current.loaded.state.lifecycle.config.as_ref();
        let here = SessionConfigRecord {
            environment: config
                .and_then(|config| config.environment.as_ref())
                .map(|environment| api::SessionEnvironment {
                    environment_id: Some(environment.environment_id.clone()),
                    directory: environment.directory.clone(),
                }),
            ..current.record.clone()
        };
        let checked = self
            .validate_config_change(current, &here, current.profile_revision, false)
            .await;
        let error = match checked {
            Ok(()) => return Ok(None),
            Err(error) if error.kind == AgentApiErrorKind::Internal => return Err(error),
            Err(error) => error,
        };
        let what = match (&current.record.source, current.profile_revision) {
            (SessionSource::Profile { profile_id, .. }, Some(revision)) => {
                format!("revision {revision} of profile {profile_id}")
            }
            _ => "the configuration".to_owned(),
        };
        Ok(Some(AgentApiError::rejected(format!(
            "{what} does not fit this session: {}. Choose another revision or configuration first, \
             or together with the environment",
            error.message.trim_end_matches('.')
        ))))
    }

    /// The profile that a session uses now, if it has no configuration of its own.
    pub(super) async fn session_profile(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<api::SessionProfile>, AgentApiError> {
        let record = self
            .store
            .read_session_config(session_id)
            .await
            .map_err(map_session_config_error)?;
        Ok(record.and_then(|record| record.source.session_profile()))
    }

    /// The place chosen for the next run, including any defaults from the chosen
    /// profile. A missing choice can mean that the active machine was cleared.
    pub(super) async fn chosen_agent_environment(
        &self,
        session_id: &SessionId,
        expected_revision: Option<u64>,
    ) -> Result<(u64, Option<api::SessionEnvironment>), AgentApiError> {
        let record = self
            .store
            .read_session_config(session_id)
            .await
            .map_err(map_session_config_error)?
            .ok_or_else(|| {
                AgentApiError::not_found(format!("no config for session {session_id}"))
            })?;
        if let Some(expected) = expected_revision
            && expected != record.revision
        {
            return Err(map_session_config_error(
                SessionConfigError::RevisionConflict {
                    session_id: session_id.clone(),
                    expected,
                    actual: record.revision,
                },
            ));
        }
        let followed = match &record.source {
            // Even a deleted profile has a last revision for its followers.
            SessionSource::Profile { revision: None, .. } => self
                .store
                .wanted_revisions(session_id)
                .await
                .map_err(map_session_config_error)?
                .filter(|wanted| wanted.config_revision == record.revision)
                .and_then(|wanted| wanted.profile_revision),
            _ => None,
        };
        let document = self
            .preparation_service()
            .config_document(&record.source, followed)
            .await?;
        let environment = document.config.environment_use.and_then(|_| {
            ::profiles::resolve_environment(
                document.environment.as_ref(),
                record.environment.as_ref(),
            )
        });
        Ok((record.revision, environment))
    }

    /// The revision of the session's own row.
    pub(super) async fn config_revision(
        &self,
        session_id: &SessionId,
    ) -> Result<u64, AgentApiError> {
        Ok(self
            .store
            .wanted_revisions(session_id)
            .await
            .map_err(map_session_config_error)?
            .map_or(0, |wanted| wanted.config_revision))
    }

    /// Whether the next run looks at something newer than what the session has.
    pub(super) async fn has_newer_config(
        &self,
        loaded: &LoadedSession,
    ) -> Result<bool, AgentApiError> {
        let wanted = self
            .store
            .wanted_revisions(&loaded.record.session_id)
            .await
            .map_err(map_session_config_error)?
            .map(wanted_origin);
        Ok(wanted.is_some() && wanted != loaded.state.lifecycle.origin)
    }

    pub(super) async fn chosen_config(
        &self,
        loaded: &LoadedSession,
    ) -> Result<Option<ChosenConfig>, AgentApiError> {
        let session_id = &loaded.record.session_id;
        let wanted = self
            .store
            .wanted_revisions(session_id)
            .await
            .map_err(map_session_config_error)?
            .map(wanted_origin);
        let record = self
            .store
            .read_session_config(session_id)
            .await
            .map_err(map_session_config_error)?;
        Ok(record.map(|record| chosen_config(record, wanted, &loaded.state.lifecycle)))
    }
}

fn chosen_config(
    record: SessionConfigRecord,
    wanted: Option<harness::ConfigOrigin>,
    lifecycle: &harness::LifecycleState,
) -> ChosenConfig {
    let refused = lifecycle.refused.as_ref();
    ChosenConfig {
        revision: record.revision,
        profile: record.source.session_profile(),
        config: match record.source {
            SessionSource::Config { config } => Some(*config),
            SessionSource::Profile { .. } => None,
        },
        environment: record.environment,
        start_model: record.model,
        status: api::SessionConfigStatus {
            applied: lifecycle
                .origin
                .as_ref()
                .map(api_projection::config_origin_to_api),
            pending: lifecycle.status == CoreAgentStatus::Open
                && wanted.is_some()
                && wanted != lifecycle.origin,
            refused: refused.map(|refused| api::ConfigRefusalView {
                origin: api_projection::config_origin_to_api(&refused.origin),
                message: refused.message.clone(),
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_pending_until_it_is_applied() {
        let origin = |config_revision, profile_revision| harness::ConfigOrigin {
            config_revision,
            profile_id: Some("coder".into()),
            profile_revision: Some(profile_revision),
        };
        let record = SessionConfigRecord {
            source: SessionSource::Profile {
                profile_id: api::ProfileId::try_new("coder").unwrap(),
                revision: None,
            },
            environment: None,
            model: ModelConfig {
                provider_id: "openai".into(),
                api_kind: "openai:responses".into(),
                model: "test".into(),
            },
            revision: 1,
            updated_at_ms: 1,
        };
        let mut lifecycle = harness::LifecycleState {
            status: CoreAgentStatus::Open,
            origin: Some(origin(1, 4)),
            ..Default::default()
        };
        let view = |wanted, lifecycle: &harness::LifecycleState| {
            chosen_config(record.clone(), Some(wanted), lifecycle)
        };
        let current = view(origin(1, 4), &lifecycle);
        assert!(!current.status.pending && current.status.refused.is_none());
        assert!(
            current
                .profile
                .as_ref()
                .is_some_and(|profile| profile.follow)
        );
        assert_eq!(current.status.applied.unwrap().profile_revision, Some(4));
        assert!(view(origin(1, 5), &lifecycle).status.pending);
        assert!(view(origin(2, 4), &lifecycle).status.pending);

        lifecycle.refused = Some(harness::ConfigRefusal {
            origin: origin(1, 5),
            message: "another provider".into(),
        });
        let refused = view(origin(1, 5), &lifecycle).status;
        // The next run tries it again.
        assert!(refused.pending);
        assert_eq!(refused.refused.unwrap().message, "another provider");
        assert!(view(origin(1, 6), &lifecycle).status.pending);
        lifecycle.status = CoreAgentStatus::Closed;
        assert!(!view(origin(1, 6), &lifecycle).status.pending);
    }
}
