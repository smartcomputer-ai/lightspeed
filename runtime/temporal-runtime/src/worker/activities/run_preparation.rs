//! Everything a session needs before its next turn, looked up in one activity.
use api::AgentApiError;
use harness::{ContextEntryKey, CoreAgentCommand, SessionId, storage::BlobStore as _};
use temporal_workflow::{
    CONFIG_INSTRUCTIONS_CONTEXT_KEY, ConfigChange, RunPreparation, RunPreparationRequest,
    config_instructions_input,
};
use temporalio_sdk::activities::ActivityError;

use super::common::activity_error;
use super::state::ActivityState;
use super::{context_refresh, model_facts::run_model_facts, preparation_activity_result};
use crate::gateway::service::{
    FactsLookup, api_config::validate_model_reasoning_effort, session_configs::NewerConfig,
    session_preparation::SessionPreparationService,
};

const INSTRUCTIONS_PREFIX: &str = "instructions";

pub(super) async fn prepare(
    state: &ActivityState,
    service: &SessionPreparationService,
    session_id: &SessionId,
    request: RunPreparationRequest,
) -> Result<Result<RunPreparation, AgentApiError>, ActivityError> {
    let RunPreparationRequest {
        mut source,
        run,
        mut context,
        identity,
    } = request;
    // First, because everything else is looked up for the configuration of the run.
    let found = match &run {
        Some(run) => match service.newer_config(session_id, &source, run).await {
            Ok(found) => found,
            Err(error) => return preparation_activity_result(Err(error)),
        },
        None => None,
    };
    let published = context.active_instruction_inputs.clone();
    let mut toolset = None;
    let change = match found {
        None => None,
        Some(NewerConfig::Refused { origin, message }) => {
            tracing::warn!(%session_id, reason = %message, "a newer configuration does not fit the session");
            Some(ConfigChange::Refused { origin, message })
        }
        Some(NewerConfig::Fits {
            next,
            toolset: prepared,
        }) => {
            let key = ContextEntryKey::new(CONFIG_INSTRUCTIONS_CONTEXT_KEY);
            context.active_instruction_inputs.remove(&key);
            if let Some(text) = next.instructions {
                let stored = service.store.put_bytes(text.into_bytes()).await;
                context.active_instruction_inputs.insert(
                    key,
                    config_instructions_input(stored.map_err(activity_error)?),
                );
            }
            toolset = Some(*prepared);
            source.config = next.config.clone();
            context.config = next.config.clone();
            Some(ConfigChange::Replaced {
                config: Box::new(next.config),
                origin: next.origin,
            })
        }
    };
    let instructions = context.active_instruction_inputs.clone();
    let config = source.config.clone();
    let model = run.as_ref().map(|run| {
        run.model_override
            .clone()
            .unwrap_or_else(|| config.model.clone())
    });
    let facts = async {
        // The authoritative check of the run's model: fresh provider facts join the
        // static ones, and a model that is not allowed fails the run. So does an effort of
        // the run that the model does not have.
        let Some((model, discovery)) = model.as_ref().zip(state.model_discovery.as_ref()) else {
            return Ok(Default::default());
        };
        let resolved = discovery.model_facts(model, FactsLookup::Fetch).await?;
        let effort = run.as_ref().and_then(|run| run.reasoning_effort.as_deref());
        if let Some(effort) = effort {
            let known = resolved.facts.reasoning_efforts.as_deref();
            validate_model_reasoning_effort(model, effort, known)?;
        }
        Ok::<_, AgentApiError>(run_model_facts(&resolved, model, &config))
    };
    let toolset = async {
        match toolset {
            Some(toolset) => Ok(toolset),
            None => service.prepare_toolset(session_id, source).await,
        }
    };
    // The model is told the identity with a run, so a refresh leaves it.
    let identity = async {
        match &run {
            Some(_) => {
                context_refresh::session_identity(state, session_id, identity.as_ref()).await
            }
            None => Ok(None),
        }
    };
    let (toolset, model_facts, context, identity) = tokio::join!(
        toolset,
        facts,
        context_refresh::refresh_context(state.runtime_projection(), context),
        identity,
    );
    let (toolset, model_facts) = match toolset.and_then(|toolset| Ok((toolset, model_facts?))) {
        Ok(prepared) => prepared,
        Err(error) => return preparation_activity_result(Err(error)),
    };
    let mut context = context?.commands;
    // The refresh publishes instructions only if it changes what it was given.
    if instructions != published && !context.iter().any(replaces_instructions) {
        context.push(CoreAgentCommand::ReplaceContextPrefix {
            expected_revision: None,
            key_prefix: ContextEntryKey::new(INSTRUCTIONS_PREFIX),
            entries: instructions,
        });
    }
    context.extend(identity?);
    Ok(Ok(RunPreparation {
        change,
        toolset,
        model_facts,
        context,
    }))
}

fn replaces_instructions(command: &CoreAgentCommand) -> bool {
    matches!(command, CoreAgentCommand::ReplaceContextPrefix { key_prefix, .. }
        if key_prefix.as_str() == INSTRUCTIONS_PREFIX)
}
