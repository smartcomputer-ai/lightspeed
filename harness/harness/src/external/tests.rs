use super::*;
use crate::{
    session::{EventSeq, SessionId},
    storage::{
        AppendSessionEvents, CreateClonedSession, CreateForkedSession, CreateSession,
        InMemorySessionStore, SessionActivity, SessionEngine, SessionLifecycleStatus, SessionStore,
        SessionStoreError, event_blob_roots,
        summary::{LastRunStatus, project_summary},
    },
};

fn create(name: &str) -> CreateSession {
    CreateSession {
        session_id: SessionId::new(name),
        display_name_source: None,
        display_name: None,
        metadata: Default::default(),
        origin: None,
        delete_after_close_ms: None,
        created_at_ms: 1,
    }
}
fn opened() -> ExternalEvent {
    ExternalEvent::Opened {
        environment_id: "dev".into(),
        agent_id: "peer".into(),
        driver: "acp".into(),
        cwd: Some("/work".into()),
    }
}

fn permission(id: &str) -> ExternalEvent {
    ExternalEvent::InteractionRequested {
        run_id: 1,
        interaction_id: id.into(),
        kind: crate::InteractionKind::Approval,
        blocking: true,
        subject: "tool".into(),
        fields: vec![],
        options: vec![ExternalInteractionOption {
            option_id: "once".into(),
            name: "Allow once".into(),
            kind: "allow_once".into(),
        }],
    }
}

#[tokio::test(flavor = "current_thread")]
async fn external_notes_retain_content_and_page_in_order_between_prompt_fences() {
    let store = InMemorySessionStore::new();
    let record = store
        .create_session_with_engine(create("recipient"), SessionEngine::External)
        .await
        .unwrap();
    let note = |key: &str, body: &[u8]| ExternalEvent::AgentMessageAccepted {
        key: ContextEntryKey::new(key),
        entry: ContextEntryInput {
            origin: Some("agent:sender".into()),
            kind: crate::ContextEntryKind::Message {
                role: crate::ContextMessageRole::User,
            },
            content: crate::ContentRef::text(BlobRef::from_bytes(body)),
            preview: None,
            provenance_ref: None,
            token_estimate: None,
        },
    };
    let first = note("runtime.agent_message.first", b"one")
        .uncommitted(1)
        .unwrap();
    assert_eq!(
        event_blob_roots(&first.event).unwrap(),
        [BlobRef::from_bytes(b"one")].into()
    );
    let second = note("runtime.agent_message.second", b"two")
        .uncommitted(2)
        .unwrap();
    let result = store
        .append(AppendSessionEvents {
            session_id: record.session_id.clone(),
            expected_head: None,
            events: vec![
                opened().uncommitted(0).unwrap(),
                first,
                ExternalEvent::InstanceStarted {
                    instance_id: "i".into(),
                }
                .uncommitted(1)
                .unwrap(),
                second,
            ],
        })
        .await
        .unwrap();
    let window = |after, through| crate::storage::ReadSessionEventRange {
        session_id: record.session_id.clone(),
        after: EventSeq::new(after),
        through: EventSeq::new(through),
        limit: 1,
    };
    assert_eq!(
        store
            .read_external_agent_messages(window(0, 4))
            .await
            .unwrap(),
        [result.entries[1].clone()]
    );
    assert!(
        store
            .read_external_agent_messages(window(2, 3))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .read_external_agent_messages(window(2, 4))
            .await
            .unwrap(),
        [result.entries[3].clone()]
    );
}

#[test]
fn external_codec_checks_kind_version_ranges_and_typed_blob_roots() {
    let blob = BlobRef::from_bytes(b"assistant reply");
    let committed = ExternalEvent::TranscriptItemCommitted {
        run_id: 1,
        instance_id: "launch".into(),
        item: ExternalTranscriptItem {
            duration_ms: None,
            item_id: "item-1".into(),
            kind: ExternalItemKind::Assistant,
            text_ref: Some(blob.clone()),
            native_ref: None,
            call_item_id: None,
            native_id: None,
            title: None,
            status: None,
            display: None,
        },
    };
    let encoded = committed.uncommitted(3).unwrap();
    assert_eq!(encoded.joins.get("run_id").map(String::as_str), Some("1"));
    assert_eq!(
        ExternalCodec.decode_event(&encoded.event).unwrap(),
        committed
    );
    assert_eq!(
        event_blob_roots(&encoded.event).unwrap(),
        [blob.clone()].into()
    );
    let gap = ExternalEvent::Gap {
        run_id: Some(1),
        instance_id: "launch".into(),
        from: 2,
        through: 5,
    };
    let mut encoded = gap.uncommitted(4).unwrap();
    assert_eq!(ExternalCodec.decode_event(&encoded.event).unwrap(), gap);
    encoded.event.payload["from"] = serde_json::json!(6);
    assert!(event_blob_roots(&encoded.event).is_err());
    encoded.event.kind = format!("{}unknown", kind::PREFIX);
    assert!(matches!(
        ExternalCodec.decode_event(&encoded.event),
        Err(CodecError::Unsupported { .. })
    ));
    let mut encoded = opened().uncommitted(1).unwrap();
    encoded.event.version += 1;
    assert!(matches!(
        ExternalCodec.decode_event(&encoded.event),
        Err(CodecError::Unsupported { .. })
    ));
    let reason = ExternalEvent::InstanceLost {
        instance_id: "launch".into(),
        reason: blob.to_string(),
    };
    assert!(
        event_blob_roots(&reason.uncommitted(5).unwrap().event)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn engine_is_immutable_and_cross_domain_appends_are_atomic() {
    let store = InMemorySessionStore::new();
    let core = store.create_session(create("core")).await.unwrap();
    assert_eq!(core.engine, SessionEngine::Core);
    let mut legacy = serde_json::to_value(&core).unwrap();
    legacy.as_object_mut().unwrap().remove("engine");
    assert_eq!(
        serde_json::from_value::<crate::storage::SessionRecord>(legacy)
            .unwrap()
            .engine,
        SessionEngine::Core
    );
    let ext = store
        .create_session_with_engine(create("external"), SessionEngine::External)
        .await
        .unwrap();
    let external = opened().uncommitted(1).unwrap();
    let mut native = external.clone();
    native.event = crate::CoreAgentCodec
        .encode_event(&crate::CoreAgentEvent::Lifecycle(
            crate::CoreAgentLifecycleEvent::Closed,
        ))
        .unwrap();
    let mut wrong_join = ExternalEvent::RunStarted { run_id: 1 }
        .uncommitted(2)
        .unwrap();
    wrong_join.joins.insert("run_id".into(), "2".into());
    for (id, events) in [
        (&core.session_id, vec![external.clone()]),
        (&ext.session_id, vec![external.clone(), native]),
        (&ext.session_id, vec![wrong_join]),
    ] {
        assert!(matches!(
            store
                .append(AppendSessionEvents {
                    session_id: id.clone(),
                    expected_head: None,
                    events
                })
                .await,
            Err(SessionStoreError::DataRejected { .. })
        ));
        assert!(store.head(id).await.unwrap().is_none());
    }
    let fork = CreateForkedSession {
        source_session_id: ext.session_id.clone(),
        session_id: SessionId::new("fork"),
        source_seq: EventSeq::new(0),
        created_at_ms: 3,
    };
    assert!(matches!(
        store.create_forked_session(fork).await,
        Err(SessionStoreError::ExternalSessionCannotBranch { .. })
    ));
    let clone = CreateClonedSession {
        source_session_id: ext.session_id,
        session_id: SessionId::new("clone"),
        created_at_ms: 3,
        opening_events: vec![],
    };
    assert!(matches!(
        store.create_cloned_session(clone).await,
        Err(SessionStoreError::ExternalSessionCannotBranch { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn catalog_replays_pending_interactions_queued_cancellation_and_interrupted_run() {
    let store = InMemorySessionStore::new();
    let original = store
        .create_session_with_engine(create("external"), SessionEngine::External)
        .await
        .unwrap();
    let accept = |run_id| ExternalEvent::RunAccepted {
        steering_target: None,
        run_id,
        submission_id: Some(SubmissionId::new(format!("request-{run_id}"))),
        source: RunSource::Input { input: vec![] },
        requested_by: None,
        notify_on_terminal: vec![],
    };
    let events = [
        opened(),
        accept(1),
        ExternalEvent::RunStarted { run_id: 1 },
        permission("first"),
        permission("second"),
        ExternalEvent::InteractionResponded {
            run_id: 1,
            interaction_id: "first".into(),
            action: crate::InteractionAction::Accept,
            option_id: Some("once".into()),
            values: Default::default(),
            note: None,
            responded_by: None,
            delivered_to: None,
            correlation_token: None,
        },
        accept(2),
        ExternalEvent::RunCancelled { run_id: 2 },
        ExternalEvent::InteractionExpired {
            run_id: 1,
            interaction_id: "second".into(),
        },
        ExternalEvent::RunInterrupted {
            run_id: 1,
            reason: "delivery uncertain".into(),
        },
        ExternalEvent::Closed {},
    ];
    let request = AppendSessionEvents {
        session_id: original.session_id.clone(),
        expected_head: None,
        events: events
            .iter()
            .enumerate()
            .map(|(i, e)| e.uncommitted(i as u64 + 1).unwrap())
            .collect(),
    };
    let committed = store.append(request).await.unwrap();
    assert_eq!(
        store
            .external_run_submission(&original.session_id, &SubmissionId::new("request-1"))
            .await
            .unwrap()
            .as_ref(),
        Some(&committed.entries[1])
    );
    assert!(
        store
            .external_run_submission(&original.session_id, &SubmissionId::new("absent"))
            .await
            .unwrap()
            .is_none()
    );
    let mut replay = original.clone();
    for entry in &committed.entries {
        project_summary(&mut replay, entry, |_| None);
        match entry.position.seq.as_u64() {
            8 => {
                assert_eq!(replay.activity, SessionActivity::Waiting);
                assert_eq!(replay.summary.active_external_run_id, Some(1));
            }
            9 => assert_eq!(replay.activity, SessionActivity::Working),
            _ => {}
        }
    }
    let catalog = store
        .load_session(&original.session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(catalog.lifecycle_status, SessionLifecycleStatus::Closed);
    assert_eq!(catalog.activity, SessionActivity::Idle);
    assert_eq!(catalog.summary, replay.summary);
    assert_eq!(catalog.summary.external_agent_id.as_deref(), Some("peer"));
    assert_eq!(catalog.summary.external_cwd.as_deref(), Some("/work"));
    assert_eq!(catalog.summary.latest_external_run_id, Some(2));
    assert_eq!(catalog.summary.active_external_run_id, None);
    assert_eq!(
        catalog.summary.last_run.unwrap().status,
        LastRunStatus::Interrupted
    );
}

#[tokio::test(flavor = "current_thread")]
async fn stored_summary_follows_external_config_replacements_and_clears() {
    let store = InMemorySessionStore::new();
    let original = store
        .create_session_with_engine(create("external-settings"), SessionEngine::External)
        .await
        .unwrap();
    assert!(original.summary.external_config.is_none());
    let options: std::collections::BTreeMap<_, _> = [
        (
            "agent/model".into(),
            ExternalConfigValue::String("fast".into()),
        ),
        ("stream".into(), ExternalConfigValue::Boolean(false)),
    ]
    .into();
    let mut head = None;
    let mut replay = original.clone();
    for (revision, expected) in [(1, options), (2, Default::default())] {
        let mut events = vec![];
        if head.is_none() {
            events.push(opened().uncommitted(1).unwrap());
        }
        events.push(
            ExternalEvent::ConfigChanged {
                revision,
                options: expected.clone(),
            }
            .uncommitted(revision + 1)
            .unwrap(),
        );
        let committed = store
            .append(AppendSessionEvents {
                session_id: original.session_id.clone(),
                expected_head: head,
                events,
            })
            .await
            .unwrap();
        for entry in &committed.entries {
            project_summary(&mut replay, entry, |_| None);
        }
        let record = store
            .load_session(&original.session_id)
            .await
            .unwrap()
            .unwrap();
        let config = record.summary.external_config.as_ref().unwrap();
        assert_eq!(config.revision, revision);
        assert_eq!(config.options, expected);
        assert_eq!(replay.summary, record.summary);
        head = record.head;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn external_submission_lookup_follows_dispatch_through_acknowledgement() {
    let store = InMemorySessionStore::new();
    let session = store
        .create_session_with_engine(create("external"), SessionEngine::External)
        .await
        .unwrap();
    let id = SubmissionId::new("steer");
    let mut head = None;
    for event in [
        ExternalEvent::CommandDispatched {
            run_id: Some(1),
            submission_id: Some(id.clone()),
            steering_input: Some(vec![]),
            operation_id: "steer".into(),
            instance_id: "peer".into(),
            agent_messages: None,
        },
        ExternalEvent::SteeringAccepted {
            run_id: 1,
            submission_id: id.clone(),
            input: vec![],
            requested_by: None,
        },
    ] {
        let append = store
            .append(AppendSessionEvents {
                session_id: session.session_id.clone(),
                expected_head: head,
                events: vec![event.uncommitted(1).unwrap()],
            })
            .await
            .unwrap();
        head = Some(append.entries[0].position.clone());
        assert_eq!(
            store
                .external_submission_event(&session.session_id, &id)
                .await
                .unwrap()
                .as_ref(),
            Some(&append.entries[0])
        );
        assert!(
            store
                .external_run_submission(&session.session_id, &id)
                .await
                .unwrap()
                .is_none()
        );
    }
}
