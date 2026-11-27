//! Continue a run whose prefix is already stored in the legacy format.
use super::*;
use harness::{
    EventSeq, SessionId,
    external::{ExternalCodec, kind},
    storage::{ReadSessionEventRange, SessionStore},
};

#[derive(Default)]
pub(super) struct Batch {
    first: Option<u64>,
    last: u64,
    bytes: Vec<u8>,
}

impl Batch {
    pub(super) fn push(&mut self, seq: u64, line: &[u8]) {
        self.first.get_or_insert(seq);
        self.last = seq;
        self.bytes.extend_from_slice(line);
        self.bytes.push(b'\n');
    }

    pub(super) async fn finish(
        self,
        blobs: &dyn BlobStore,
        run_id: Option<u64>,
        instance: &str,
    ) -> Result<Option<ExternalEvent>, ActivityError> {
        let Some(from) = self.first else {
            return Ok(None);
        };
        let batch_ref = blobs.put_bytes(self.bytes).await.map_err(activity_error)?;
        Ok(Some(ExternalEvent::UpdatesImported {
            run_id,
            instance_id: instance.into(),
            from,
            through: self.last,
            driver: "acp-v1".into(),
            batch_ref,
            replay: false,
        }))
    }
}

pub(super) async fn has_legacy_prefix(
    sessions: &dyn SessionStore,
    session: &SessionId,
    run: u64,
    instance: &str,
    mut through: EventSeq,
) -> Result<bool, ActivityError> {
    while through.as_u64() > 0 {
        let after = EventSeq::new(through.as_u64().saturating_sub(128));
        let page = sessions
            .read_range(ReadSessionEventRange {
                session_id: session.clone(),
                after,
                through,
                limit: 128,
            })
            .await
            .map_err(session_store_failure)?;
        for entry in page.entries.iter().rev() {
            if !matches!(
                entry.event.kind.as_str(),
                kind::RUN_ACCEPTED | kind::UPDATES_IMPORTED
            ) {
                continue;
            }
            match ExternalCodec.decode_event(&entry.event).map_err(invalid)? {
                ExternalEvent::RunAccepted { run_id, .. } if run == run_id => return Ok(false),
                ExternalEvent::UpdatesImported {
                    run_id: Some(run_id),
                    instance_id,
                    replay: false,
                    ..
                } if run == run_id && instance == instance_id => return Ok(true),
                _ => {}
            }
        }
        through = after;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::storage::{
        AppendSessionEvents, CreateSession, InMemoryBlobStore, InMemorySessionStore, SessionEngine,
    };

    #[tokio::test(flavor = "current_thread")]
    async fn a_mid_message_upgrade_finishes_only_that_run_in_its_original_format() {
        let sessions = InMemorySessionStore::new();
        let blobs = InMemoryBlobStore::new();
        let session = SessionId::new("upgraded");
        let record = sessions
            .create_session_with_engine(
                CreateSession {
                    session_id: session.clone(),
                    display_name: None,
                    metadata: Default::default(),
                    origin: None,
                    created_at_ms: 1,
                    delete_after_close_ms: None,
                },
                SessionEngine::External,
            )
            .await
            .unwrap();
        let accepted = |run_id| ExternalEvent::RunAccepted {
            run_id,
            submission_id: None,
            source: harness::RunSource::Input { input: vec![] },
            requested_by: None,
            notify_on_terminal: vec![],
        };
        let frame = |text: &str| {
            serde_json::to_vec(&json!({
            "jsonrpc":"2.0","method":"session/update","params":{"sessionId":"old","update":{
                "sessionUpdate":"agent_message_chunk","messageId":"same","content":{"type":"text","text":text}
            }}
        })).unwrap()
        };
        let mut suffix = Batch::default();
        suffix.push(2, &frame(" world"));
        let events = [
            ExternalEvent::Opened {
                environment_id: "env".into(),
                agent_id: "a".into(),
                driver: "acp".into(),
                cwd: None,
            },
            accepted(1),
            ExternalEvent::UpdatesImported {
                run_id: Some(1),
                instance_id: "instance".into(),
                from: 1,
                through: 1,
                driver: "acp-v1".into(),
                batch_ref: blobs.put_bytes(frame("Hello")).await.unwrap(),
                replay: false,
            },
            suffix
                .finish(&blobs, Some(1), "instance")
                .await
                .unwrap()
                .unwrap(),
            ExternalEvent::RunCompleted {
                run_id: 1,
                stop_reason: "end_turn".into(),
                output_ref: None,
            },
            accepted(2),
        ];
        let entries = sessions
            .append(AppendSessionEvents {
                session_id: session.clone(),
                expected_head: None,
                events: events.iter().map(|e| e.uncommitted(1).unwrap()).collect(),
            })
            .await
            .unwrap()
            .entries;
        let run = api_projection::external::external_runs(&entries)
            .unwrap()
            .remove(&1)
            .unwrap();
        assert_eq!(
            run.detail(&sessions, &blobs, &record)
                .await
                .unwrap()
                .output_text
                .as_deref(),
            Some("Hello world")
        );
        assert!(
            has_legacy_prefix(&sessions, &session, 1, "instance", EventSeq::new(3))
                .await
                .unwrap()
        );
        assert!(
            !has_legacy_prefix(&sessions, &session, 2, "instance", EventSeq::new(6))
                .await
                .unwrap()
        );
        assert!(
            !has_legacy_prefix(&sessions, &session, 1, "replacement", EventSeq::new(3))
                .await
                .unwrap()
        );
    }
}
