//! The agents that a session works with, for the catalog in its context: its parent, siblings
//! and children. All others are found with `agent_list`.
use harness::{
    SessionId,
    storage::{SessionEngine, SessionLifecycleStatus, SessionRecord, SessionStore},
};
use tools::agent_list::{AgentDirectoryEntry, AgentRelation};

const MOST: usize = 100;

/// Sorted by ID, and whether there are more.
pub(super) async fn related(
    sessions: &dyn SessionStore,
    caller: &SessionId,
) -> anyhow::Result<(Vec<AgentDirectoryEntry>, bool)> {
    let Some(actor) = sessions.load_session(caller).await? else {
        return Ok(Default::default());
    };
    if actor.engine != SessionEngine::Core
        || actor.lifecycle_status == SessionLifecycleStatus::Closed
    {
        return Ok(Default::default());
    }
    let mut entries: Vec<_> = sessions
        .list_open_children(caller, None, MOST + 1)
        .await?
        .into_iter()
        .map(|record| entry(record, AgentRelation::Child))
        .collect();
    if let Some(origin) = &actor.origin
        && let Some(parent) = sessions.load_session(&origin.parent_session_id).await?
        && parent.lifecycle_status == SessionLifecycleStatus::Open
    {
        // One more, because the caller is among them.
        let siblings = sessions
            .list_open_children(&parent.session_id, None, MOST + 2)
            .await?;
        entries.extend(
            siblings
                .into_iter()
                .filter(|record| record.session_id != *caller)
                .map(|record| entry(record, AgentRelation::Sibling)),
        );
        // It is never cut off.
        entries.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        entries.insert(0, entry(parent, AgentRelation::Parent));
    }
    let more = entries.len() > MOST;
    entries.truncate(MOST);
    Ok((entries, more))
}

fn entry(record: SessionRecord, relation: AgentRelation) -> AgentDirectoryEntry {
    AgentDirectoryEntry {
        session_id: record.session_id.to_string(),
        relation,
        engine: record.engine,
        environment_id: record
            .origin
            .as_ref()
            .and_then(|origin| match &origin.agent {
                harness::storage::SubagentOriginAgent::External { external } => {
                    Some(external.environment_id.clone())
                }
                _ => None,
            }),
        agent: record.origin.map(|origin| origin.agent.name().to_owned()),
        // Keep both the catalog text and its provenance stable across renames.
        // The live agent_list result carries the current name and its source.
        label: None,
        label_source: None,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use harness::storage::{
        AppendSessionEvents, CreateSession, InMemorySessionStore, SessionOrigin, SessionOriginKind,
        SubagentOriginAgent,
    };

    fn profile(name: &str) -> SubagentOriginAgent {
        SubagentOriginAgent::Profile {
            profile_id: name.into(),
            profile_revision: 1,
        }
    }

    pub(in crate::worker) async fn open(
        sessions: &InMemorySessionStore,
        id: &str,
        origin: Option<(&str, SubagentOriginAgent)>,
        time: u64,
    ) {
        let session_id = SessionId::new(id);
        let external = match &origin {
            Some((_, SubagentOriginAgent::External { external })) => Some(external.clone()),
            _ => None,
        };
        let engine = if external.is_some() {
            SessionEngine::External
        } else {
            SessionEngine::Core
        };
        let origin = origin.map(|(parent, agent)| SessionOrigin {
            kind: SessionOriginKind::Subagent,
            parent_session_id: SessionId::new(parent),
            parent_run_id: 1,
            root_session_id: SessionId::new(parent),
            depth: 1,
            invocation_id: id.into(),
            agent,
            limits: Default::default(),
        });
        sessions
            .create_session_with_engine(
                CreateSession {
                    session_id: session_id.clone(),
                    display_name: Some(id.into()),
                    display_name_source: Some(harness::storage::DisplayNameSource::User),
                    metadata: Default::default(),
                    origin,
                    delete_after_close_ms: None,
                    created_at_ms: time,
                },
                engine,
            )
            .await
            .unwrap();
        let event = if let Some(external) = external {
            harness::external::ExternalEvent::Opened {
                environment_id: external.environment_id,
                agent_id: external.agent_id,
                cwd: None,
                driver: "acp".into(),
            }
            .uncommitted(time)
            .unwrap()
        } else {
            let config = harness::SessionConfig::new(harness::ModelSelection {
                api_kind: harness::ProviderApiKind::OpenAiResponses,
                provider_id: "test".into(),
                model: "test".into(),
            });
            harness::CoreAgentCodec
                .encode_uncommitted(&harness::UncommittedCoreAgentEvent {
                    observed_at_ms: time,
                    joins: Default::default(),
                    event: harness::CoreAgentEvent::Lifecycle(
                        harness::CoreAgentLifecycleEvent::Opened {
                            config,
                            origin: Default::default(),
                        },
                    ),
                })
                .unwrap()
        };
        sessions
            .append(AppendSessionEvents {
                session_id,
                expected_head: None,
                events: vec![event],
            })
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_session_works_with_its_parent_siblings_and_children() {
        let sessions = InMemorySessionStore::new();
        let external = harness::SubagentExternalConfig {
            environment_id: "dev".into(),
            agent_id: "codex".into(),
        };
        open(&sessions, "root", None, 1).await;
        open(&sessions, "other_root", None, 1).await;
        for (id, parent, agent) in [
            ("agent_self", "root", profile("engineer")),
            ("agent_peer", "root", profile("engineer")),
            (
                "agent_external",
                "root",
                SubagentOriginAgent::External { external },
            ),
            (
                "agent_child",
                "agent_self",
                SubagentOriginAgent::Config { config_revision: 1 },
            ),
            ("agent_nephew", "agent_peer", profile("engineer")),
            ("agent_stranger", "other_root", profile("engineer")),
        ] {
            open(&sessions, id, Some((parent, agent)), 2).await;
        }
        let (found, more) = related(&sessions, &SessionId::new("agent_self"))
            .await
            .unwrap();
        assert!(!more);
        assert_eq!(found[2].environment_id.as_deref(), Some("dev"));
        assert_eq!(
            found
                .iter()
                .map(|entry| (entry.session_id.as_str(), entry.relation, entry.engine))
                .collect::<Vec<_>>(),
            [
                ("root", AgentRelation::Parent, SessionEngine::Core),
                ("agent_child", AgentRelation::Child, SessionEngine::Core),
                (
                    "agent_external",
                    AgentRelation::Sibling,
                    SessionEngine::External
                ),
                ("agent_peer", AgentRelation::Sibling, SessionEngine::Core),
            ]
        );
        // Work must not change what the prompt cache holds.
        let external_id = SessionId::new("agent_external");
        sessions
            .append(AppendSessionEvents {
                expected_head: sessions.head(&external_id).await.unwrap(),
                session_id: external_id,
                events: vec![
                    harness::external::ExternalEvent::RunStarted { run_id: 1 }
                        .uncommitted(10)
                        .unwrap(),
                ],
            })
            .await
            .unwrap();
        let again = related(&sessions, &SessionId::new("agent_self")).await;
        assert_eq!(again.unwrap().0, found);
        assert!(
            related(&sessions, &SessionId::new("gone"))
                .await
                .unwrap()
                .0
                .is_empty()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_large_family_is_cut_and_says_so() {
        let sessions = InMemorySessionStore::new();
        open(&sessions, "root", None, 1).await;
        for n in 0..=MOST {
            let id = format!("agent_{n:03}");
            open(&sessions, &id, Some(("root", profile("engineer"))), 2).await;
        }
        let (children, more) = related(&sessions, &SessionId::new("root")).await.unwrap();
        assert_eq!((children.len(), more), (MOST, true));
        let (family, more) = related(&sessions, &SessionId::new("agent_100"))
            .await
            .unwrap();
        assert_eq!((family.len(), more), (MOST, true));
        assert_eq!(family[0].relation, AgentRelation::Parent);
    }
}
