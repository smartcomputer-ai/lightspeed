//! Fold an external session's whole log into its controller state. A
//! controller that starts for a session with history, and a force close
//! without a controller, both continue from this fold.
use harness::{
    CodecError, SessionId,
    external::{ExternalCodec, ExternalSessionState, kind},
    storage::{ReadSessionEvents, SessionStore, SessionStoreError},
};

/// Events read per page while folding.
const FOLD_PAGE_EVENTS: usize = 512;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ExternalLogError {
    #[error(transparent)]
    Store(#[from] SessionStoreError),
    #[error("invalid external session event: {0}")]
    Codec(#[from] CodecError),
}

pub(crate) async fn fold(
    store: &dyn SessionStore,
    session_id: &SessionId,
) -> Result<ExternalSessionState, ExternalLogError> {
    let mut state = ExternalSessionState::default();
    let mut after = None;
    loop {
        let page = store
            .read_after(ReadSessionEvents {
                session_id: session_id.clone(),
                after,
                limit: FOLD_PAGE_EVENTS,
            })
            .await?;
        for entry in &page.entries {
            if entry.event.kind.starts_with(kind::PREFIX) {
                let event = ExternalCodec.decode_event(&entry.event)?;
                state.apply(&entry.position, &event);
            } else {
                state.head = Some(entry.position.clone());
            }
        }
        match (page.next_after, page.entries.last()) {
            (Some(next), Some(_)) if !page.complete => after = Some(next),
            _ => return Ok(state),
        }
    }
}
