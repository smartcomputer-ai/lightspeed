//! `folder/wait`: until a folder has changed and is quiet again.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use environment_protocol::{
    data::folder::{AwaitedFolder, WaitFoldersParams, WaitFoldersResponse},
    error::ProtocolError,
};

use super::{FolderManager, lock};
use crate::dispatch::RequestContext;

/// A folder that keeps changing is reported after so many times the pause.
const MAX_PAUSES: u32 = 10;
/// Between comparisons of a folder that is not watched, and that take no time.
const POLL: Duration = Duration::from_secs(2);
const BREATH: Duration = Duration::from_millis(20);
/// A comparison takes at most this part of the time.
const POLL_SHARE: u32 = 10;
/// Between comparisons of a watched folder.
const WATCHED_POLL: Duration = Duration::from_secs(60);

enum Next {
    Gone,
    Changed,
    Compare,
    Look(Instant),
}

impl FolderManager {
    pub async fn wait(
        &self,
        ctx: &RequestContext,
        params: WaitFoldersParams,
    ) -> Result<WaitFoldersResponse, ProtocolError> {
        let limits = &self.inner.config.limits;
        let max_wait = self.inner.config.max_wait_ms;
        for (field, value) in [("waitMs", params.wait_ms), ("settleMs", params.settle_ms)] {
            if value > max_wait {
                return Err(ProtocolError::above_ceiling(field, value, max_wait));
            }
        }
        if params.folders.len() > limits.max_folders as usize {
            return Err(ProtocolError::above_ceiling(
                "folders",
                params.folders.len() as u64,
                u64::from(limits.max_folders),
            ));
        }
        let deadline = Instant::now() + Duration::from_millis(params.wait_ms);
        let pause = Duration::from_millis(params.settle_ms);
        self.open_rest(None).await;
        let mut news = self.inner.news.subscribe();
        // Since when each folder has something to say.
        let mut noticed = HashMap::new();
        loop {
            news.borrow_and_update();
            let mut response = WaitFoldersResponse::default();
            let mut next = deadline;
            for awaited in &params.folders {
                match self.look(awaited, pause, &mut noticed) {
                    Next::Gone => response.gone.push(awaited.folder_id.clone()),
                    Next::Changed => {
                        if let Some(folder) = self.find(&awaited.folder_id) {
                            response.folders.push(lock(&folder.live).status.clone());
                        }
                    }
                    Next::Compare => {
                        next = Instant::now();
                        if let Some(folder) = self.find(&awaited.folder_id) {
                            tokio::select! {
                                () = ctx.cancel.cancelled() => {
                                    return Err(ProtocolError::cancelled());
                                }
                                // One that was disconnected meanwhile is found
                                // to be gone in the next round.
                                done = self.compare_since(&folder, Instant::now()) => {
                                    if done.is_err() {
                                        next = Instant::now() + POLL;
                                    }
                                    let count = lock(&folder.live).status.change_count;
                                    if count == awaited.change_count {
                                        // It was nothing. What comes next gets
                                        // its own time to settle.
                                        noticed.remove(awaited.folder_id.as_str());
                                    }
                                }
                            }
                        }
                    }
                    Next::Look(at) => next = next.min(at),
                }
            }
            if !response.folders.is_empty() || !response.gone.is_empty() {
                return Ok(response);
            }
            if Instant::now() >= deadline {
                return Ok(response);
            }
            tokio::select! {
                () = ctx.cancel.cancelled() => return Err(ProtocolError::cancelled()),
                () = tokio::time::sleep_until(next.into()) => {}
                // Many files that change make a lot of news.
                _ = news.changed() => tokio::time::sleep(BREATH).await,
            }
        }
    }

    fn look<'a>(
        &self,
        awaited: &'a AwaitedFolder,
        pause: Duration,
        noticed: &mut HashMap<&'a str, Instant>,
    ) -> Next {
        let Some(folder) = self.find(&awaited.folder_id) else {
            return Next::Gone;
        };
        let live = lock(&folder.live);
        if live.status.connection != awaited.connection {
            return Next::Gone;
        }
        let now = Instant::now();
        let has_changed = live.status.change_count != awaited.change_count;
        let is_active = live
            .compared
            .is_none_or(|(activity, _)| activity != live.activity);
        if has_changed || is_active {
            let since = *noticed.entry(&awaited.folder_id).or_insert(now);
            // Not all the time, if something is written all the time.
            let rested = live.ended_at + live.took * 2;
            let quiet = (live.active_at + pause)
                .min(since + pause * MAX_PAUSES)
                .max(rested);
            if now < quiet {
                return Next::Look(quiet);
            }
            // Without events, only another comparison can tell that it is quiet.
            let is_quiet = live.status.watched
                || live
                    .compared
                    .is_some_and(|(_, began)| began >= live.active_at + pause)
                || now >= since + pause * MAX_PAUSES;
            if is_active || !is_quiet {
                return Next::Compare;
            }
            return Next::Changed;
        }
        noticed.remove(awaited.folder_id.as_str());
        let age = if live.status.watched {
            WATCHED_POLL
        } else {
            POLL.max(live.took * POLL_SHARE)
        };
        let poll = live.ended_at + age;
        let at = live.due.map_or(poll, |due| due.min(poll));
        if at <= now {
            Next::Compare
        } else {
            Next::Look(at)
        }
    }
}
