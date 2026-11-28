//! Scoped projections of the direct sessions that a native agent can reach.
use harness::{
    SessionId, SubagentsFeature,
    storage::{BlobStore, SessionEngine, SessionLifecycleStatus, SessionRecord, SessionStore},
};
use tools::agent_list::{AgentDirectoryEntry, AgentListEntry, AgentListOutput, AgentRelation};

const PAGE_SIZE: usize = 100;

/// A prepared catalog uses the proposed own grant. A live tool also intersects its
/// pinned invocation grant with the session's current grant.
pub(super) enum OwnGrant<'a> {
    Prepared(Option<&'a SubagentsFeature>),
    Invocation(Option<&'a SubagentsFeature>),
}

pub(super) async fn list(
    sessions: &dyn SessionStore,
    blobs: &dyn BlobStore,
    caller: &SessionId,
    own: OwnGrant<'_>,
    after: Option<&SessionId>,
) -> anyhow::Result<AgentListOutput> {
    let Some(actor) = sessions.load_session(caller).await? else {
        return Ok(AgentListOutput::default());
    };
    if actor.engine != SessionEngine::Core
        || actor.lifecycle_status == SessionLifecycleStatus::Closed
    {
        return Ok(AgentListOutput::default());
    }
    let mut entries = Vec::new();
    let current;
    let grants = match own {
        OwnGrant::Prepared(grant) => grant.map(|grant| (grant, grant)),
        OwnGrant::Invocation(Some(pinned)) => {
            current = session_grant(sessions, blobs, &actor).await?;
            current.as_ref().map(|grant| (pinned, grant))
        }
        OwnGrant::Invocation(None) => None,
    };
    if let Some(grants) = grants {
        entries = related_children(
            sessions,
            caller,
            caller,
            AgentRelation::Child,
            grants,
            after,
        )
        .await?;
    }
    if let Some(origin) = actor.origin.as_ref()
        && let Some(parent) = sessions.load_session(&origin.parent_session_id).await?
        && parent.engine == SessionEngine::Core
        && parent.lifecycle_status == SessionLifecycleStatus::Open
        && let Some(grant) = session_grant(sessions, blobs, &parent).await?
        && origin.agent.permitted_by(&grant)
    {
        entries.extend(
            related_children(
                sessions,
                &parent.session_id,
                caller,
                AgentRelation::Sibling,
                (&grant, &grant),
                after,
            )
            .await?,
        );
        if after.is_none_or(|after| parent.session_id > *after) {
            entries.push(entry(parent, AgentRelation::Parent));
        }
    }
    entries.sort_by(|left, right| left.session.session_id.cmp(&right.session.session_id));
    let more = entries.len() > PAGE_SIZE;
    entries.truncate(PAGE_SIZE);
    Ok(AgentListOutput {
        next_after: more.then(|| entries[PAGE_SIZE - 1].session.session_id.clone()),
        agents: entries,
    })
}

async fn session_grant(
    sessions: &dyn SessionStore,
    blobs: &dyn BlobStore,
    record: &SessionRecord,
) -> anyhow::Result<Option<SubagentsFeature>> {
    Ok(crate::checkpoint::load_reduction(sessions, blobs, record)
        .await?
        .reduced
        .core_state
        .lifecycle
        .config
        .and_then(|c| c.features.subagents))
}

async fn related_children(
    sessions: &dyn SessionStore,
    parent: &SessionId,
    caller: &SessionId,
    relation: AgentRelation,
    grants: (&SubagentsFeature, &SubagentsFeature),
    after: Option<&SessionId>,
) -> anyhow::Result<Vec<AgentListEntry>> {
    let mut cursor = after.cloned();
    let mut matches = Vec::new();
    loop {
        let records = sessions
            .list_open_children(parent, cursor.as_ref(), PAGE_SIZE + 1)
            .await?;
        let full_page = records.len() > PAGE_SIZE;
        cursor = records.last().map(|r| r.session_id.clone());
        for record in records {
            if record.session_id != *caller
                && record.origin.as_ref().is_some_and(|origin| {
                    origin.agent.permitted_by(grants.0) && origin.agent.permitted_by(grants.1)
                })
            {
                matches.push(entry(record, relation));
                if matches.len() > PAGE_SIZE {
                    return Ok(matches);
                }
            }
        }
        if !full_page {
            return Ok(matches);
        }
    }
}

fn entry(record: SessionRecord, relation: AgentRelation) -> AgentListEntry {
    AgentListEntry {
        session: AgentDirectoryEntry {
            session_id: record.session_id.to_string(),
            relation,
            engine: record.engine,
            agent: record.origin.map(|origin| origin.agent.name().to_owned()),
            label: record.display_name,
        },
        activity: record.activity,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use harness::storage::{
        AppendSessionEvents, CreateSession, InMemoryBlobStore, InMemorySessionStore, SessionOrigin,
        SessionOriginKind, SubagentOriginAgent,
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
        grant: Option<SubagentsFeature>,
        time: u64,
    ) {
        let session_id = SessionId::new(id);
        let external = matches!(&origin, Some((_, SubagentOriginAgent::External { .. })));
        let engine = if external {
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
                    metadata: Default::default(),
                    origin,
                    delete_after_close_ms: None,
                    created_at_ms: time,
                },
                engine,
            )
            .await
            .unwrap();
        let event = if external {
            harness::external::ExternalEvent::Opened {
                environment_id: "dev".into(),
                agent_id: "acp".into(),
                cwd: None,
                driver: "acp".into(),
            }
            .uncommitted(time)
            .unwrap()
        } else {
            let mut config = crate::worker::default_session_config(harness::ModelSelection {
                api_kind: harness::ProviderApiKind::OpenAiResponses,
                provider_id: "test".into(),
                model: "test".into(),
            });
            config.features.subagents = grant;
            harness::CoreAgentCodec
                .encode_uncommitted(&harness::UncommittedCoreAgentEvent {
                    observed_at_ms: time,
                    joins: Default::default(),
                    event: harness::CoreAgentEvent::Lifecycle(
                        harness::CoreAgentLifecycleEvent::Opened { config },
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
    async fn native_leaf_discovers_its_granted_parent_and_siblings_including_external() {
        let sessions = InMemorySessionStore::new();
        let blobs = InMemoryBlobStore::new();
        let external = harness::SubagentExternalConfig {
            name: "reviewer".into(),
            environment_id: "dev".into(),
            agent_id: "acp".into(),
        };
        let grant = SubagentsFeature {
            agents: vec![harness::SubagentAgentConfig {
                profile_id: "engineer".into(),
            }],
            external_agents: vec![external.clone()],
            ..Default::default()
        };
        open(&sessions, "root", None, Some(grant.clone()), 1).await;
        open(
            &sessions,
            "agent_self",
            Some(("root", profile("engineer"))),
            None,
            2,
        )
        .await;
        open(
            &sessions,
            "agent_peer",
            Some(("root", profile("engineer"))),
            None,
            3,
        )
        .await;
        open(
            &sessions,
            "agent_external",
            Some(("root", SubagentOriginAgent::External { external })),
            None,
            4,
        )
        .await;
        open(
            &sessions,
            "agent_revoked",
            Some(("root", profile("old"))),
            None,
            5,
        )
        .await;
        open(&sessions, "other_root", None, Some(grant), 6).await;
        open(
            &sessions,
            "other_child",
            Some(("other_root", profile("engineer"))),
            None,
            7,
        )
        .await;

        let leaf = SessionId::new("agent_self");
        let live = list(&sessions, &blobs, &leaf, OwnGrant::Invocation(None), None)
            .await
            .unwrap();
        let reachable = live
            .agents
            .iter()
            .map(|e| {
                (
                    e.session.session_id.as_str(),
                    e.session.relation,
                    e.session.engine,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reachable,
            [
                (
                    "agent_external",
                    AgentRelation::Sibling,
                    SessionEngine::External
                ),
                ("agent_peer", AgentRelation::Sibling, SessionEngine::Core),
                ("root", AgentRelation::Parent, SessionEngine::Core),
            ]
        );
        let snapshot =
            crate::worker::subagent_catalog_snapshot(None, &sessions, &blobs, &leaf, None)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            snapshot.sessions,
            live.agents
                .into_iter()
                .map(|e| e.session)
                .collect::<Vec<_>>()
        );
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
        let working = list(&sessions, &blobs, &leaf, OwnGrant::Invocation(None), None)
            .await
            .unwrap();
        assert_eq!(
            working.agents[0].activity,
            harness::storage::SessionActivity::Working
        );
        let refreshed =
            crate::worker::subagent_catalog_snapshot(None, &sessions, &blobs, &leaf, None)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            snapshot, refreshed,
            "activity or recency must not change a cached directory"
        );

        let revoked = list(
            &sessions,
            &blobs,
            &SessionId::new("agent_revoked"),
            OwnGrant::Invocation(None),
            None,
        )
        .await
        .unwrap();
        assert!(revoked.agents.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn directory_pages_sort_by_id_before_truncation_and_filter_revoked_bindings() {
        let sessions = InMemorySessionStore::new();
        let blobs = InMemoryBlobStore::new();
        let grant = SubagentsFeature {
            agents: vec![harness::SubagentAgentConfig {
                profile_id: "engineer".into(),
            }],
            ..Default::default()
        };
        open(&sessions, "root", None, Some(grant.clone()), 1).await;
        open(
            &sessions,
            "agent_000_old",
            Some(("root", profile("old"))),
            None,
            2,
        )
        .await;
        for n in 0..=PAGE_SIZE {
            open(
                &sessions,
                &format!("agent_{n:03}"),
                Some(("root", profile("engineer"))),
                None,
                (n + 2) as u64,
            )
            .await;
        }

        let id = SessionId::new("root");
        let first = list(
            &sessions,
            &blobs,
            &id,
            OwnGrant::Invocation(Some(&grant)),
            None,
        )
        .await
        .unwrap();
        assert_eq!(first.agents.len(), PAGE_SIZE);
        assert_eq!(first.agents[0].session.session_id, "agent_000");
        assert_eq!(first.next_after.as_deref(), Some("agent_099"));
        let after = first.next_after.map(SessionId::new);
        let second = list(
            &sessions,
            &blobs,
            &id,
            OwnGrant::Invocation(Some(&grant)),
            after.as_ref(),
        )
        .await
        .unwrap();
        assert_eq!(second.agents.len(), 1);
        assert_eq!(second.agents[0].session.session_id, "agent_100");
        assert_eq!(second.next_after, None);
        let old_pin = SubagentsFeature {
            agents: vec![harness::SubagentAgentConfig {
                profile_id: "old".into(),
            }],
            ..Default::default()
        };
        assert!(
            list(
                &sessions,
                &blobs,
                &id,
                OwnGrant::Invocation(Some(&old_pin)),
                None
            )
            .await
            .unwrap()
            .agents
            .is_empty()
        );
    }
}
