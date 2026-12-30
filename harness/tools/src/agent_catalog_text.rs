//! Catalog text rendered once by the publisher.

use crate::{
    agent_close::AGENT_CLOSE_TOOL_NAME,
    agent_list::bounded_label,
    agents::{AGENT_ASSIGN_TOOL_NAME, AGENT_START_TOOL_NAME, SubagentCatalogSnapshot},
};

pub(crate) fn agent_catalog_text(catalog: &SubagentCatalogSnapshot) -> String {
    let mut text = String::new();
    if catalog.can_start {
        let choices = start_choices(catalog);
        if choices.is_empty() {
            text.push_str("No allowed installed agents are advertised on this machine.\n");
        } else {
            text.push_str(&format!(
                "To start a child with {AGENT_START_TOOL_NAME}, supply `input` and exactly one of the following choices.\n{choices}",
            ));
        }
        text.push_str(&format!(
            "\nUse {AGENT_ASSIGN_TOOL_NAME} for follow-up work with your direct children. Await or detach each promise before finishing. Children keep their conversation until you use {AGENT_CLOSE_TOOL_NAME} or this session closes.\n\n",
        ));
    }
    let targets = match (catalog.configure_self, catalog.own_config) {
        (true, true) => Some("yourself (`session_id: \"self\"`) and your direct children"),
        (true, false) => Some("only yourself (`session_id: \"self\"`)"),
        (false, true) => Some("only your direct children"),
        (false, false) => None,
    };
    if let Some(targets) = targets {
        text.push_str(&format!("You can use agent_configure for {targets}.\n"));
    }
    let is_child = catalog
        .sessions
        .iter()
        .any(|entry| entry.relation == crate::agent_list::AgentRelation::Parent);
    let can_message = catalog.can_start || catalog.shared_sessions || is_child;
    if can_message {
        if catalog.shared_sessions {
            text.push_str("You can read and message sessions in your tree and those shared with the universe. Use agent_list with `scope: \"all\"` to include shared sessions. ");
        } else {
            text.push_str("You can read and message other sessions in your tree. ");
        }
        text.push_str("Use agent_list for current names and activity, agent_read for history and agent_message to leave a note without starting work.\n");
    }
    if text.is_empty() && catalog.sessions.is_empty() {
        return "No other agents are currently available.".into();
    }
    if !catalog.sessions.is_empty() {
        text.push_str("\nOpen sessions:\n");
        for session in &catalog.sessions {
            let relationship = match session.relation {
                crate::agent_list::AgentRelation::Parent => "parent",
                crate::agent_list::AgentRelation::Child => "child",
                crate::agent_list::AgentRelation::Sibling => "sibling",
                crate::agent_list::AgentRelation::Tree => "same tree",
                crate::agent_list::AgentRelation::Other => "other",
            };
            text.push_str(&format!(
                "- {}: {relationship} ({})",
                session.session_id,
                session.engine.as_str()
            ));
            if let Some(agent) = &session.agent {
                text.push_str(&format!(" {agent}"));
            }
            if let Some(environment_id) = &session.environment_id {
                text.push_str(&format!(" on {environment_id}"));
            }
            text.push('\n');
        }
    }
    if catalog.more_sessions && can_message {
        text.push_str("Use agent_list to page through all of them.\n");
    }
    if !catalog.can_start {
        return text;
    }
    let time_limit = match catalog.limits.run_timeout_ms {
        Some(run_timeout_ms) => format!("{} s per assignment", run_timeout_ms / 1_000),
        None => "no time limit per assignment".to_owned(),
    };
    text.push_str(&format!(
        "\nLimits for this session's tree: depth {}, {} outstanding assignments, {time_limit}. An assignment frees its slot when it ends.",
        catalog.limits.max_depth,
        catalog.limits.max_concurrent,
    ));
    text
}

fn start_choices(catalog: &SubagentCatalogSnapshot) -> String {
    let mut text = String::new();
    if catalog.all_profiles {
        text.push_str("- profile: Any profile ID from universe_list(kind=\"profile\").\n");
    }
    if catalog.own_config {
        text.push_str("- config: Supply your own configuration. Use `config: {}` for the default model with no optional capabilities.\n");
    }
    for agent in &catalog.agents {
        let name = agent
            .display_name
            .as_deref()
            .filter(|name| !name.trim().is_empty() && *name != agent.profile_id)
            .map(|name| format!(" ({:?})", bounded_label(name)))
            .unwrap_or_default();
        text.push_str(&format!(
            "- profile: {}{name}\n",
            serde_json::json!(agent.profile_id)
        ));
        match agent
            .description
            .as_deref()
            .filter(|d| !d.trim().is_empty())
        {
            Some(description) => text.push_str(&format!("  {description}\n")),
            None => text.push_str("  (no description)\n"),
        }
        if agent.missing {
            text.push_str(
                "  (this profile is currently missing; runs will fail until it is restored)\n",
            );
        }
    }
    for target in &catalog.environment_agents {
        text.push_str(&format!(
            "- installed_agent on your environment: {}\n",
            serde_json::json!(target)
        ));
    }
    if !catalog.installed_elsewhere.is_none() {
        let allowed = match &catalog.installed_elsewhere {
            harness::Selection::All(_) => "any installed agent".to_owned(),
            harness::Selection::Listed(names) => format!("one of {}", serde_json::json!(names)),
        };
        text.push_str(&format!(
            "- installed_agent on another environment: Choose {allowed}. Check `installed_agents` with universe_read(kind=\"environment\", id=...) and pass `environment.environment_id`.\n",
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::SubagentCatalogAgent;

    #[test]
    fn catalog_shows_the_minimal_start_only_when_custom_configuration_is_allowed() {
        let mut catalog = SubagentCatalogSnapshot::new(vec![], vec![], Default::default());
        catalog.can_start = true;
        assert!(!agent_catalog_text(&catalog).contains("agent_start"));
        catalog.all_profiles = true;
        let profiles = agent_catalog_text(&catalog);
        assert!(profiles.contains("exactly one"));
        assert!(profiles.contains(r#"universe_list(kind="profile")"#));
        assert!(!profiles.contains("config: {}"));
        assert!(!profiles.contains("installed_agent"));

        catalog.own_config = true;
        catalog.environment_agents.push("codex".into());
        let all = agent_catalog_text(&catalog);
        assert!(all.contains("config: {}"));
        assert!(all.contains("profile:"));
        assert!(all.contains("installed_agent"));
    }

    #[test]
    fn external_only_catalog_identifies_environment_targets_and_their_existing_children() {
        let mut catalog = SubagentCatalogSnapshot::new(
            Vec::new(),
            vec!["codex".into(), "claude".into()],
            harness::SubagentLimits::default(),
        );
        catalog
            .sessions
            .push(crate::agent_list::AgentDirectoryEntry {
                session_id: "child-review".into(),
                agent: Some("codex".into()),
                environment_id: Some("dev".into()),
                label: Some("review the API".into()),
                label_source: Some(harness::storage::DisplayNameSource::User),
                relation: crate::agent_list::AgentRelation::Child,
                engine: harness::storage::SessionEngine::External,
            });
        let text = agent_catalog_text(&catalog);
        assert!(text.contains("- installed_agent on your environment: \"claude\"\n- installed_agent on your environment: \"codex\"\n"));
        assert!(text.contains("agent_message"));
        assert!(text.contains("child-review: child (external) codex on dev"));
        assert!(!text.contains("review the API"));
        catalog.sessions[0].label = Some("Changed".into());
        catalog.sessions[0].label_source = None;
        assert_eq!(agent_catalog_text(&catalog), text);
    }

    #[test]
    fn configuration_and_reach_are_independent_of_start_choices() {
        let mut catalog = SubagentCatalogSnapshot::new(vec![], vec![], Default::default());
        catalog.configure_self = true;
        let own = agent_catalog_text(&catalog);
        assert!(own.contains("only yourself"));
        assert!(!own.contains("agent_list"));
        assert!(!own.contains("agent_start"));

        catalog.configure_self = false;
        catalog.shared_sessions = true;
        let shared = agent_catalog_text(&catalog);
        assert!(shared.contains(r#"scope: "all""#));
        assert!(shared.contains("agent_message"));
        assert!(!shared.contains("agent_configure"));
        assert!(!shared.contains("agent_start"));

        catalog.can_start = true;
        catalog.shared_sessions = false;
        catalog.own_config = true;
        let children = agent_catalog_text(&catalog);
        assert!(children.contains("only your direct children"));
        assert!(!children.contains("shared with the universe"));

        catalog.configure_self = true;
        catalog.installed_elsewhere = harness::Selection::Listed(vec!["codex".into()]);
        let both = agent_catalog_text(&catalog);
        assert!(both.contains(r#"yourself (`session_id: "self"`) and your direct children"#));
        assert!(both.contains(r#"["codex"]"#));
        assert!(both.contains("environment.environment_id"));
        assert!(!both.contains("on your environment"));
    }

    #[test]
    fn catalog_text_lists_agents_descriptions_and_limits() {
        let catalog = SubagentCatalogSnapshot::new(
            vec![
                SubagentCatalogAgent {
                    profile_id: "reviewer".to_owned(),
                    display_name: Some("Reviewer".to_owned()),
                    description: Some("Reviews a PR for correctness.".to_owned()),
                    missing: false,
                },
                SubagentCatalogAgent {
                    profile_id: "gone".to_owned(),
                    display_name: None,
                    description: None,
                    missing: true,
                },
            ],
            Vec::new(),
            harness::SubagentLimits::default(),
        );
        let text = agent_catalog_text(&catalog);
        assert!(text.contains(r#"- profile: "reviewer" ("Reviewer")"#));
        assert!(text.contains("Reviews a PR for correctness."));
        assert!(text.contains("currently missing"));
        assert!(text.contains("depth 2, 8 outstanding assignments"));
        assert!(text.contains("no time limit per assignment"));
        assert!(text.contains(AGENT_START_TOOL_NAME));
        assert!(text.contains(AGENT_ASSIGN_TOOL_NAME));
        assert!(text.contains(AGENT_CLOSE_TOOL_NAME));
        assert!(text.contains("agent_message"));

        let limited = SubagentCatalogSnapshot::new(
            catalog.agents.clone(),
            Vec::new(),
            harness::SubagentLimits {
                run_timeout_ms: Some(90_000),
                ..harness::SubagentLimits::default()
            },
        );
        let limited = agent_catalog_text(&limited);
        assert!(limited.contains("90 s per assignment"));
        assert!(!limited.contains("no time limit"));
    }
}
