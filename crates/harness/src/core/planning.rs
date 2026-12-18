//! Core planning composition for deterministic session progress.

use crate::{
    CoreAgentEventProposal, CoreAgentState, PlanningError,
    core::components::{context, interaction, run, tooling, turn},
};

/// Consults the approval, run, tool, context, and turn planners in order and
/// returns the first non-empty batch of proposals.
pub fn plan_next(state: &CoreAgentState) -> Result<Vec<CoreAgentEventProposal>, PlanningError> {
    // The host must materialize the result first. Cancellation remains a
    // normal run transition and never needs the result.
    if state
        .runs
        .active
        .as_ref()
        .is_some_and(|run| run.needs_preparation())
    {
        return Ok(Vec::new());
    }
    for plan in [
        interaction::plan_interaction_next,
        run::plan_next,
        tooling::plan_next,
        context::plan_next,
        turn::plan_next,
    ] {
        let proposals = plan(state)?;
        if !proposals.is_empty() {
            return Ok(proposals);
        }
    }
    Ok(Vec::new())
}
