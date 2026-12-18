//! Catalog text rendered once by the publisher.

use crate::{
    agent_close::AGENT_CLOSE_TOOL_NAME,
    agent_list::bounded_label,
    subagents::{AGENT_DELEGATE_TOOL_NAME, AGENT_RUN_TOOL_NAME, SubagentCatalogSnapshot},
};

pub(crate) fn subagent_catalog_text(catalog: &SubagentCatalogSnapshot) -> String {
    let mut text = String::new();
    let can_delegate = !catalog.agents.is_empty() || !catalog.external_agents.is_empty();
    if can_delegate {
        text.push_str(&format!(
            "{AGENT_RUN_TOOL_NAME} waits for the result. {AGENT_DELEGATE_TOOL_NAME} lets you continue: await its promise or detach it before finishing. Choose one target: `agent` or `environment_agent` creates a child; `child_session_id` reuses its conversation. Children stay open for follow-ups until you use {AGENT_CLOSE_TOOL_NAME} or this session closes.\n\n",
        ));
    }
    if !can_delegate && catalog.sessions.is_empty() {
        return "No sub-agents are currently available.".into();
    }
    text.push_str("Use agent_list for current labels and activity. agent_message leaves a note for `parent`, a child or a sibling without waking them.\n\n");
    for agent in &catalog.agents {
        let name = agent
            .display_name
            .as_deref()
            .filter(|name| !name.trim().is_empty() && *name != agent.profile_id)
            .map(|name| format!(" ({:?})", bounded_label(name)))
            .unwrap_or_default();
        text.push_str(&format!("- {}{name}\n", agent.profile_id));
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
    for target in &catalog.external_agents {
        text.push_str(&format!(
            "- environment_agent: {}\n",
            serde_json::json!(target)
        ));
    }
    if !catalog.sessions.is_empty() {
        text.push_str("\nOpen sessions:\n");
        for session in &catalog.sessions {
            let relationship = match session.relation {
                crate::agent_list::AgentRelation::Parent => "parent",
                crate::agent_list::AgentRelation::Child => "child",
                crate::agent_list::AgentRelation::Sibling => "sibling",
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
            if let Some(label) = &session.label {
                text.push_str(&format!(" label={:?}", bounded_label(label)));
                if let Some(source) = session.label_source {
                    text.push_str(&format!(" label_source={}", source.as_str()));
                }
            }
            text.push('\n');
        }
    }
    if catalog.more_sessions {
        text.push_str("Use agent_list to page through all reachable sessions.\n");
    }
    if !can_delegate {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subagents::SubagentCatalogAgent;

    #[test]
    fn external_only_catalog_identifies_environment_targets_and_their_existing_children() {
        let mut catalog = SubagentCatalogSnapshot::new(
            Vec::new(),
            Vec::new(),
            harness::SubagentLimits::default(),
        );
        for environment_id in ["dev", "remote"] {
            catalog
                .external_agents
                .push(harness::SubagentExternalConfig {
                    environment_id: environment_id.into(),
                    agent_id: "codex".into(),
                });
        }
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
        let text = subagent_catalog_text(&catalog);
        for target in &catalog.external_agents {
            assert!(text.contains(&format!("environment_agent: {}", serde_json::json!(target))));
        }
        assert!(text.contains("agent_message"));
        assert!(text.contains(r#"child-review: child (external) codex on dev label="review the API" label_source=user"#));

        let entry = &mut catalog.sessions[0];
        let mut legacy = serde_json::to_value(&*entry).unwrap();
        assert_eq!(legacy["label_source"], "user");
        legacy.as_object_mut().unwrap().remove("label_source");
        *entry = serde_json::from_value(legacy).unwrap();
        entry.label = Some(format!("a\"\n- fake\u{2028}{}tail", "界".repeat(200)));
        let text = subagent_catalog_text(&catalog);
        assert!(text.contains(r#"label="a\"\n- fake\u{2028}"#));
        assert!(text.contains("…\""));
        assert!(!text.contains("tail"));
        assert!(!text.contains("label_source="));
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
        let text = subagent_catalog_text(&catalog);
        assert!(text.contains(r#"- reviewer ("Reviewer")"#));
        assert!(text.contains("Reviews a PR for correctness."));
        assert!(text.contains("currently missing"));
        assert!(text.contains("depth 2, 8 outstanding assignments"));
        assert!(text.contains("no time limit per assignment"));
        assert!(text.contains(AGENT_RUN_TOOL_NAME));
        assert!(text.contains(AGENT_DELEGATE_TOOL_NAME));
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
        let limited = subagent_catalog_text(&limited);
        assert!(limited.contains("90 s per assignment"));
        assert!(!limited.contains("no time limit"));
    }
}
