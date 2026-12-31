use super::*;

/// Build only the per-run overrides supplied by `session/runs/start`.
/// Session defaults remain in `SessionConfig` and are resolved by the harness
/// from its live state; they must not be copied into the override document.
pub(super) fn run_config_for_start(
    session_config: &SessionConfig,
    api_config: Option<RunStartConfig>,
) -> Result<RunConfig, AgentApiError> {
    let mut run_config = RunConfig::default();
    apply_run_start_config(&mut run_config, session_config, api_config)?;
    Ok(run_config)
}

/// The configuration of a session as the harness keeps it. `resolve_config` has filled in the
/// defaults.
pub(crate) fn session_config_from_api(
    config: api::ActiveConfig,
) -> Result<SessionConfig, AgentApiError> {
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
    } = config;
    let options = model.options.clone();
    let model = model_selection_from_api(model.route())?;
    if let Some(effort) = options.reasoning_effort.as_deref() {
        validate_reasoning_effort(&model.api_kind, effort)?;
    }
    let processing_tier = options
        .processing_tier
        .map(|tier| processing_tier_from_api(&model, tier))
        .transpose()?;
    let machine = |environment: api::SessionEnvironment| {
        Some(harness::SessionEnvironment {
            environment_id: environment.environment_id?,
            directory: environment.directory,
        })
    };
    Ok(SessionConfig {
        options: harness::ModelOptions {
            reasoning_effort: options.reasoning_effort,
            max_output_tokens: options.max_output_tokens,
            processing_tier,
            parallel_tool_use: options.parallel_tool_use,
            input_limit_tokens: options.input_limit_tokens,
            compaction: options.compaction.map(compaction_policy_from_api),
            tool_choice: None,
        },
        model,
        environment: environment.and_then(machine),
        environment_use: environment_use.map(|environment_use| harness::EnvironmentUse {
            access: environment_access_from_api(environment_use.access),
            instructions: environment_use.instructions,
            skills: environment_use.skills,
            mcp_servers: environment_use.mcp_servers,
        }),
        workspaces: workspaces.map(|workspaces| harness::WorkspacesConfig {
            attached: workspaces
                .attached
                .into_iter()
                .map(|attachment| harness::WorkspaceAttachment {
                    path: attachment.path,
                    workspace_id: attachment.workspace_id,
                    access: match attachment.access {
                        api::WorkspaceAccess::Read => harness::WorkspaceAccess::Read,
                        api::WorkspaceAccess::Edit => harness::WorkspaceAccess::Edit,
                    },
                })
                .collect(),
            instructions: workspaces.instructions,
            skills: workspaces.skills,
        }),
        mcp_servers,
        agents: agents.map(|agents| {
            let limits = agent_limits(&agents);
            harness::AgentsConfig {
                profiles: selection_from_api(agents.profiles),
                installed: selection_from_api(agents.installed),
                reach: agents
                    .reach
                    .map(|api::SelectAll::All| harness::SelectAll::All),
                configure: agents.configure,
                configure_self: agents.configure_self,
                limits,
            }
        }),
        universe: universe.map(|universe| harness::UniverseConfig {
            environments: selection_from_api(universe.environments),
            mcp_servers: selection_from_api(universe.mcp_servers),
            workspaces: selection_from_api(universe.workspaces),
        }),
        models: selection_from_api(models),
        tools: harness::ToolsConfig {
            web_fetch: tools.web_fetch,
            web_search: tools.web_search.map(|search| harness::WebSearchConfig {
                allowed_domains: search.allowed_domains,
                blocked_domains: search.blocked_domains,
            }),
            timers: tools.timers,
            code_mode: tools.code_mode.map(|code_mode| {
                let defaults = harness::CodeModeConfig::default();
                harness::CodeModeConfig {
                    timeout_ms: code_mode.timeout_ms.unwrap_or(defaults.timeout_ms),
                    max_tool_calls: code_mode.max_tool_calls.unwrap_or(defaults.max_tool_calls),
                }
            }),
        },
    })
}

fn selection_from_api(selection: api::Selection) -> harness::Selection {
    match selection {
        api::Selection::All(_) => harness::Selection::ALL,
        api::Selection::Listed(ids) => harness::Selection::Listed(ids),
    }
}

fn processing_tier_from_api(
    model: &ModelSelection,
    tier: api::ModelProcessingTier,
) -> Result<harness::ModelProcessingTier, AgentApiError> {
    if model.provider_id != "openai"
        || !matches!(
            model.api_kind,
            ProviderApiKind::OpenAiResponses | ProviderApiKind::OpenAiCompletions
        )
    {
        return Err(AgentApiError::invalid_request(
            "processingTier is supported only by the built-in openai provider",
        ));
    }
    Ok(match tier {
        api::ModelProcessingTier::Standard => harness::ModelProcessingTier::Standard,
        api::ModelProcessingTier::Fast => harness::ModelProcessingTier::Fast,
        api::ModelProcessingTier::Flex => harness::ModelProcessingTier::Flex,
    })
}

pub(super) fn environment_access_from_api(
    access: api::EnvironmentAccess,
) -> harness::EnvironmentAccess {
    match access {
        api::EnvironmentAccess::Read => harness::EnvironmentAccess::Read,
        api::EnvironmentAccess::Edit => harness::EnvironmentAccess::Edit,
        api::EnvironmentAccess::Exec => harness::EnvironmentAccess::Exec,
    }
}

pub(super) fn apply_run_start_config(
    run_config: &mut RunConfig,
    session_config: &SessionConfig,
    api_config: Option<RunStartConfig>,
) -> Result<(), AgentApiError> {
    let Some(api_config) = api_config else {
        return Ok(());
    };
    let RunStartConfig {
        model,
        options,
        limits,
    } = api_config;
    let effective_model = if let Some(model) = model {
        let model = model_selection_from_api(model)?;
        run_config.model_override = Some(model.clone());
        model
    } else {
        session_config.model.clone()
    };
    if let Some(options) = options {
        if let Some(effort) = &options.reasoning_effort {
            validate_reasoning_effort(&effective_model.api_kind, effort)?;
        }
        run_config.reasoning_effort = options.reasoning_effort;
        run_config.max_output_tokens = options.max_output_tokens;
        run_config.parallel_tool_use = options.parallel_tool_use;
        run_config.processing_tier = options
            .processing_tier
            .map(|tier| processing_tier_from_api(&effective_model, tier))
            .transpose()?;
    }
    if let Some(limits) = limits {
        apply_run_limits_config(run_config, limits);
    }
    run_config
        .validate_provider_compatibility(&session_config.model)
        .map_err(|error| AgentApiError::invalid_request(error.message()))
}

pub(super) fn agent_limits(agents: &api::Agents) -> harness::SubagentLimits {
    let defaults = harness::SubagentLimits::default();
    harness::SubagentLimits {
        max_depth: agents.max_depth.unwrap_or(defaults.max_depth),
        max_concurrent: agents.max_concurrent.unwrap_or(defaults.max_concurrent),
        run_timeout_ms: agents.run_timeout_ms,
    }
}

pub(super) fn apply_run_limits_config(run_config: &mut RunConfig, limits: RunLimitsConfig) {
    if let Some(max_turns) = limits.max_turns {
        run_config.max_turns = Some(max_turns);
    }
}

/// Known reasoning effort tiers per provider api kind. Enforced at the
/// admission boundary so typos fail the put/run request, not the first
/// generation; the vocabulary is the runtime adapters' own so admission
/// never accepts a tier the adapter rejects (or the reverse).
pub(super) fn validate_reasoning_effort(
    api_kind: &ProviderApiKind,
    effort: &str,
) -> Result<(), AgentApiError> {
    let supported = reasoning_effort_vocabulary(api_kind);
    if supported.contains(&effort) {
        Ok(())
    } else {
        Err(AgentApiError::invalid_request(format!(
            "unsupported reasoning effort {effort:?} for {api_kind:?}; supported: {}",
            supported.join(", ")
        )))
    }
}

/// The reasoning effort tiers the adapter of `api_kind` can send: the union
/// over the API's models.
pub(super) fn reasoning_effort_vocabulary(api_kind: &ProviderApiKind) -> &'static [&'static str] {
    llm_runtime::params::reasoning_effort_tiers(api_kind)
}

/// The effort against the model's own efforts, when the catalog knows them.
/// The API kind's vocabulary is checked separately, and always.
pub(crate) fn validate_model_reasoning_effort(
    model: &ModelSelection,
    effort: &str,
    model_efforts: Option<&[String]>,
) -> Result<(), AgentApiError> {
    match model_efforts {
        Some([]) => Err(AgentApiError::invalid_request(format!(
            "{} takes no reasoning effort setting; leave reasoning effort unset",
            model.model
        ))),
        Some(efforts) if !efforts.iter().any(|known| known == effort) => {
            Err(AgentApiError::invalid_request(format!(
                "{} does not support reasoning effort {effort:?}; supported: {}",
                model.model,
                efforts.join(", ")
            )))
        }
        _ => Ok(()),
    }
}

pub(super) fn compaction_policy_from_api(policy: api::CompactionPolicy) -> CompactionPolicy {
    match policy {
        api::CompactionPolicy::Disabled => CompactionPolicy::Disabled,
        api::CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens,
        } => CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens,
        },
        api::CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens,
            target_tokens,
        } => CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens,
            target_tokens,
        },
    }
}

pub(super) fn model_selection_from_api(
    model: ModelConfig,
) -> Result<ModelSelection, AgentApiError> {
    Ok(ModelSelection {
        api_kind: api_kind_from_str(&model.api_kind)?,
        provider_id: model.provider_id,
        model: model.model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_model_override_keeps_provider_identity_and_api_kind() {
        let model = ModelSelection {
            provider_id: "deepseek".into(),
            api_kind: ProviderApiKind::OpenAiCompletions,
            model: "deepseek-model".into(),
        };
        let session = SessionConfig::new(model);
        for (provider, kind, allowed) in [
            ("deepseek", "openai:completions", true),
            ("glm", "openai:completions", false),
            ("deepseek", "openai:responses", false),
        ] {
            let result = apply_run_start_config(
                &mut RunConfig::default(),
                &session,
                Some(api::RunStartConfig {
                    model: Some(api::ModelConfig {
                        provider_id: provider.into(),
                        api_kind: kind.into(),
                        model: "another-model".into(),
                    }),
                    ..Default::default()
                }),
            );
            if allowed {
                result.unwrap();
            } else {
                assert!(
                    matches!(result, Err(error) if error.kind == api::AgentApiErrorKind::InvalidRequest)
                );
            }
        }
    }

    #[test]
    fn completions_accepts_current_openai_reasoning_vocabulary() {
        for effort in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
            validate_reasoning_effort(&ProviderApiKind::OpenAiCompletions, effort)
                .unwrap_or_else(|error| panic!("{effort} should be supported: {error}"));
        }
    }

    #[test]
    fn responses_accepts_max() {
        validate_reasoning_effort(&ProviderApiKind::OpenAiResponses, "max").unwrap();
    }

    #[test]
    fn effort_outside_the_models_efforts_is_refused() {
        let model = ModelSelection {
            provider_id: "openai".into(),
            api_kind: ProviderApiKind::OpenAiResponses,
            model: "gpt-6.2-sol".into(),
        };
        let efforts = ["low", "medium", "high", "xhigh", "max"].map(str::to_owned);

        validate_model_reasoning_effort(&model, "max", Some(&efforts)).unwrap();
        let error = validate_model_reasoning_effort(&model, "none", Some(&efforts)).unwrap_err();
        assert_eq!(error.kind, api::AgentApiErrorKind::InvalidRequest);
        assert!(error.message.contains("gpt-6.2-sol"), "{}", error.message);
        assert!(error.message.contains("xhigh"), "{}", error.message);
        let error = validate_model_reasoning_effort(&model, "low", Some(&[])).unwrap_err();
        assert_eq!(error.kind, api::AgentApiErrorKind::InvalidRequest);
    }

    #[test]
    fn unknown_model_efforts_fall_back_to_the_vocabulary() {
        let model = ModelSelection {
            provider_id: "litellm".into(),
            api_kind: ProviderApiKind::OpenAiCompletions,
            model: "acme".into(),
        };
        // Unknown model efforts accept anything; the vocabulary is checked
        // on its own.
        validate_model_reasoning_effort(&model, "max", None).unwrap();
        assert!(validate_reasoning_effort(&model.api_kind, "ultra").is_err());
    }

    #[test]
    fn completions_rejects_unknown_reasoning_effort() {
        assert!(validate_reasoning_effort(&ProviderApiKind::OpenAiCompletions, "ultra").is_err());
    }

    #[test]
    fn anthropic_accepts_current_effort_vocabulary_including_xhigh() {
        for effort in ["none", "low", "medium", "high", "xhigh", "max"] {
            validate_reasoning_effort(&ProviderApiKind::AnthropicMessages, effort)
                .unwrap_or_else(|error| panic!("{effort} should be supported: {error}"));
        }
        assert!(validate_reasoning_effort(&ProviderApiKind::AnthropicMessages, "minimal").is_err());
    }

    #[test]
    fn admission_effort_vocabulary_matches_runtime_adapters() {
        for (api_kind, tiers) in [
            (
                ProviderApiKind::OpenAiResponses,
                llm_runtime::params::OPENAI_REASONING_EFFORT_TIERS,
            ),
            (
                ProviderApiKind::AnthropicMessages,
                llm_runtime::params::ANTHROPIC_REASONING_EFFORT_TIERS,
            ),
            (
                ProviderApiKind::OpenAiCompletions,
                llm_runtime::params::OPENAI_COMPLETIONS_REASONING_EFFORT_TIERS,
            ),
        ] {
            for effort in tiers {
                validate_reasoning_effort(&api_kind, effort)
                    .unwrap_or_else(|error| panic!("{api_kind:?} {effort}: {error}"));
            }
            assert!(validate_reasoning_effort(&api_kind, "ultra").is_err());
        }
    }
}
