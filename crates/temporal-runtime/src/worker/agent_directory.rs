//! Scoped projections of the direct sessions that a native agent can reach.
use harness::{
    EnvironmentsFeature, FeaturesConfig, SessionId, SubagentsFeature,
    storage::{BlobStore, SessionEngine, SessionLifecycleStatus, SessionRecord, SessionStore},
};
use tools::agent_list::{AgentDirectoryEntry, AgentListEntry, AgentListOutput, AgentRelation};

const PAGE_SIZE: usize = 100;

/// A prepared catalog uses the proposed own grant. A live tool also intersects its
/// pinned invocation grant with the session's current grant.
pub(super) enum OwnGrant<'a> {
    Prepared(
        Option<&'a SubagentsFeature>,
        Option<&'a EnvironmentsFeature>,
    ),
    Invocation(
        Option<&'a SubagentsFeature>,
        Option<&'a EnvironmentsFeature>,
    ),
}

#[derive(Clone, Copy)]
struct Grant<'a> {
    subagents: &'a SubagentsFeature,
    environments: Option<&'a EnvironmentsFeature>,
}

impl<'a> Grant<'a> {
    fn from_features(features: &'a FeaturesConfig) -> Option<Self> {
        Some(Self {
            subagents: features.subagents.as_ref()?,
            environments: features.environments.as_ref(),
        })
    }

    fn permits(self, agent: &harness::storage::SubagentOriginAgent) -> bool {
        agent.permitted_by(self.subagents, self.environments)
    }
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
        OwnGrant::Prepared(subagents, environments) => subagents.map(|subagents| {
            let grant = Grant {
                subagents,
                environments,
            };
            (grant, grant)
        }),
        OwnGrant::Invocation(Some(pinned), environments) => {
            current = session_features(sessions, blobs, &actor).await?;
            current
                .as_ref()
                .and_then(Grant::from_features)
                .map(|current| {
                    (
                        Grant {
                            subagents: pinned,
                            environments,
                        },
                        current,
                    )
                })
        }
        OwnGrant::Invocation(None, _) => None,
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
        && let Some(features) = session_features(sessions, blobs, &parent).await?
        && let Some(grant) = Grant::from_features(&features)
        && grant.permits(&origin.agent)
    {
        entries.extend(
            related_children(
                sessions,
                &parent.session_id,
                caller,
                AgentRelation::Sibling,
                (grant, grant),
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

async fn session_features(
    sessions: &dyn SessionStore,
    blobs: &dyn BlobStore,
    record: &SessionRecord,
) -> anyhow::Result<Option<FeaturesConfig>> {
    Ok(crate::checkpoint::load_reduction(sessions, blobs, record)
        .await?
        .reduced
        .core_state
        .lifecycle
        .config
        .map(|c| c.features))
}

async fn related_children(
    sessions: &dyn SessionStore,
    parent: &SessionId,
    caller: &SessionId,
    relation: AgentRelation,
    (pinned, current): (Grant<'_>, Grant<'_>),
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
                    pinned.permits(&origin.agent) && current.permits(&origin.agent)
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
            label: record
                .display_name
                .as_deref()
                .map(|name| tools::agent_list::bounded_label(name).into_owned()),
            label_source: record.display_name_source,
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
            let mut config = crate::worker::default_session_config(harness::ModelSelection {
                api_kind: harness::ProviderApiKind::OpenAiResponses,
                provider_id: "test".into(),
                model: "test".into(),
            });
            if grant.as_ref().is_some_and(|g| g.allow_environment_agents) {
                config.features.environments = Some(EnvironmentsFeature {
                    environments: vec![harness::EnvironmentAttachment {
                        environment_id: "dev".into(),
                        default: false,
                        access: harness::EnvironmentAccess::Exec,
                        working_directory: None,
                    }],
                    ..Default::default()
                });
            }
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
            environment_id: "dev".into(),
            agent_id: "acp".into(),
        };
        let grant = SubagentsFeature {
            agents: vec![harness::SubagentAgentConfig {
                profile_id: "engineer".into(),
            }],
            allow_environment_agents: true,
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
        open(
            &sessions,
            "agent_detached",
            Some((
                "root",
                SubagentOriginAgent::External {
                    external: harness::SubagentExternalConfig {
                        environment_id: "detached".into(),
                        agent_id: "acp".into(),
                    },
                },
            )),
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
        let live = list(
            &sessions,
            &blobs,
            &leaf,
            OwnGrant::Invocation(None, None),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            live.agents[0].session.environment_id.as_deref(),
            Some("dev")
        );
        assert_eq!(
            live.agents[0].session.label_source,
            Some(harness::storage::DisplayNameSource::User)
        );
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
        let snapshot = crate::worker::subagent_catalog_snapshot(
            None,
            &sessions,
            &blobs,
            &leaf,
            None,
            None,
            vec![],
        )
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
        let working = list(
            &sessions,
            &blobs,
            &leaf,
            OwnGrant::Invocation(None, None),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            working.agents[0].activity,
            harness::storage::SessionActivity::Working
        );
        let refreshed = crate::worker::subagent_catalog_snapshot(
            None,
            &sessions,
            &blobs,
            &leaf,
            None,
            None,
            vec![],
        )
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
            OwnGrant::Invocation(None, None),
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
            OwnGrant::Invocation(Some(&grant), None),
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
            OwnGrant::Invocation(Some(&grant), None),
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
                OwnGrant::Invocation(Some(&old_pin), None),
                None
            )
            .await
            .unwrap()
            .agents
            .is_empty()
        );
    }
}
