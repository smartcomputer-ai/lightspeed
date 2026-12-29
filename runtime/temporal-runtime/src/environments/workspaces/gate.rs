//! What a command, a file tool or an installed agent waits for before it uses a
//! machine with connected workspaces, and what the end of a run waits for.
//!
//! 1. One query says whether every folder has the latest revision of its workspace. If
//!    so, nobody waits.
//! 2. What is behind is synced once, and waited for, but never for long. A sync that
//!    has failed, or that somebody has been waiting for already, is not waited for
//!    again. So a folder that is stuck delays one command and not each of them.
//! 3. The command names the states that it relies on, and the daemon starts it only if
//!    they are in place. Nobody else knows of an empty disk, or of a change in a folder
//!    that is read-only.
//!
//! A folder that is still behind is used as it is, and the result says so. Only a folder
//! that was never complete holds a command back.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use environment_protocol::data::folder::{FolderAccess, RequiredFolder};
use environments::{
    CommandFolder, CommandFolders, EnvironmentId, EnvironmentRegistryError,
    EnvironmentWorkspaceStore, SyncNeed, VfsWorkspaceId, WorkspaceSyncStatus,
};
use harness::SessionId;
use store_pg::{
    PgStore,
    changes::{ChangeBus, ChangeKind, wait_for_change},
};
use temporal_workflow::WORKSPACE_SYNC_WAIT;
use tokio::time::Instant;
use uuid::Uuid;

use super::notices::{WHERE_TO_LOOK, incomplete_text, notice_sentences, outdated_sentence};

/// Notifications can get lost.
const FALLBACK: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct FolderGate {
    universe_id: Uuid,
    pub(super) store: Arc<dyn EnvironmentWorkspaceStore>,
    changes: Arc<ChangeBus>,
    /// How long anybody waits for a sync.
    wait: Duration,
}

/// The folders a command can rely on, and what its caller has to know.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReadyFolders {
    pub(crate) required: Vec<RequiredFolder>,
    /// One sentence for each folder that is not up to date.
    pub(crate) outdated: Vec<String>,
    last_notice: u64,
    heard_notice: Option<u64>,
    /// A sync has left something out, and the session does not know where to look it up.
    point_there: bool,
    /// There are connected folders at all.
    pub(crate) any: bool,
}

impl ReadyFolders {
    fn seen(looked: &CommandFolders) -> Self {
        Self {
            last_notice: looked.last_notice,
            heard_notice: looked.heard_notice,
            point_there: !looked.told_where_to_look
                && looked.folders.iter().any(|folder| folder.may_lose_work),
            any: !looked.folders.is_empty(),
            ..Self::default()
        }
    }

    /// For a command that runs already, and waits for nothing.
    pub(crate) fn of_running(looked: CommandFolders) -> Self {
        Self::seen(&looked)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FolderReadiness {
    Ready(ReadyFolders),
    /// Nothing may run yet, because a folder was never complete.
    NotYet(String),
    /// The same, and it stays so until somebody changes something.
    Never(String),
}

impl FolderReadiness {
    /// `late` are the folders that are used as they are.
    fn of(looked: &CommandFolders, late: &BTreeSet<VfsWorkspaceId>) -> Self {
        let mut ready = ReadyFolders::seen(looked);
        for folder in &looked.folders {
            let Some((state, _)) = folder.synced else {
                let text = incomplete_text(folder);
                let stopped =
                    folder.status == WorkspaceSyncStatus::Stopped && !folder.has_open_request();
                return if stopped {
                    Self::Never(text)
                } else {
                    Self::NotYet(text)
                };
            };
            if late.contains(&folder.workspace_id) {
                ready.outdated.push(outdated_sentence(folder));
            } else {
                ready.required.push(RequiredFolder {
                    folder_id: folder.workspace_id.to_string(),
                    connection: folder.connection,
                    state,
                });
            }
        }
        Self::Ready(ready)
    }
}

impl FolderGate {
    pub(crate) fn new(
        universe_id: Uuid,
        store: Arc<dyn EnvironmentWorkspaceStore>,
        changes: Arc<ChangeBus>,
    ) -> Self {
        Self {
            universe_id,
            store,
            changes,
            wait: WORKSPACE_SYNC_WAIT,
        }
    }

    pub(crate) fn from_pg_store(store: &Arc<PgStore>) -> Self {
        Self::new(
            store.config().universe_id,
            store.clone(),
            store.changes().clone(),
        )
    }

    #[cfg(test)]
    pub(crate) fn waiting_for(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// The query. It can run while the machine is dialed.
    pub(crate) async fn look(
        &self,
        environment_id: &EnvironmentId,
        session_id: Option<&SessionId>,
    ) -> Result<CommandFolders, EnvironmentRegistryError> {
        self.store
            .read_command_folders(environment_id, session_id)
            .await
    }

    /// Bring what is behind in `looked` up to date. Without connected folders, or if
    /// all are up to date, this does nothing.
    pub(crate) async fn ready(
        &self,
        environment_id: &EnvironmentId,
        session_id: Option<&SessionId>,
        looked: CommandFolders,
    ) -> Result<FolderReadiness, EnvironmentRegistryError> {
        self.announce(environment_id, &looked).await;
        let before = (looked.heard_notice, looked.last_notice);
        let behind = ids_of(&looked, |folder| !folder.is_up_to_date());
        let mut readiness = self
            .sync_and_look(environment_id, session_id, looked, behind, false)
            .await?;
        if let FolderReadiness::Ready(ready) = &mut readiness
            && let (Some(session_id), (None, last)) = (session_id, before)
            && ready.any
        {
            // From its first use on, a session is told what happens in the folders, also
            // to what it changes with this very call.
            self.store
                .hear_notices(environment_id, session_id, None, last, false)
                .await?;
            ready.heard_notice = Some(last);
        }
        Ok(readiness)
    }

    /// [`Self::look`] and [`Self::ready`] for something that no command starts, such
    /// as an installed agent.
    pub(crate) async fn usable(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<FolderReadiness, EnvironmentRegistryError> {
        let looked = self.look(environment_id, None).await?;
        self.ready(environment_id, None, looked).await
    }

    /// Bring what was changed on the machine into the workspaces. Returns the workspaces
    /// that do not have all of it in time. A machine that is away has not changed anything
    /// since, unless somebody has just reached it.
    pub(crate) async fn save(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<String>, EnvironmentRegistryError> {
        let mut looked = self.look(environment_id, None).await?;
        // What was never complete has not been used either.
        let changeable = ids_of(&looked, |folder| {
            folder.access == FolderAccess::Edit
                && folder.synced.is_some()
                && (!folder.away || folder.has_open_request())
        });
        let late = self
            .sync(
                environment_id,
                None,
                &mut looked,
                changeable,
                SyncNeed::Save,
                false,
            )
            .await?;
        Ok(late.iter().map(VfsWorkspaceId::to_string).collect())
    }

    /// Whoever comes here has reached the machine. If it was not there when it was
    /// last looked for, say so, because the next look can be minutes away. Nobody has
    /// to wait for that. Folders that are behind are asked for anyway.
    async fn announce(&self, environment_id: &EnvironmentId, looked: &CommandFolders) {
        let away: Vec<_> = ids_of(looked, |folder| {
            folder.away && folder.is_up_to_date() && !folder.has_open_request()
        })
        .into_iter()
        .collect();
        if !away.is_empty()
            && let Err(error) = self
                .store
                .request_sync(environment_id, &away, SyncNeed::Use)
                .await
        {
            tracing::warn!(%environment_id, %error, "could not say that a machine is back");
        }
    }

    pub(super) async fn sync_and_look(
        &self,
        environment_id: &EnvironmentId,
        session_id: Option<&SessionId>,
        mut looked: CommandFolders,
        folders: BTreeSet<VfsWorkspaceId>,
        refused: bool,
    ) -> Result<FolderReadiness, EnvironmentRegistryError> {
        let late = self
            .sync(
                environment_id,
                session_id,
                &mut looked,
                folders,
                SyncNeed::Use,
                refused,
            )
            .await?;
        Ok(FolderReadiness::of(&looked, &late))
    }

    /// Ask for a sync of `folders` and wait for it. Returns those that do not have what
    /// is needed. `looked` is what was seen last.
    ///
    /// A sync that was under way already can bring the revision. That is enough, unless
    /// the daemon has `refused` a folder: then it takes one that began after that.
    async fn sync(
        &self,
        environment_id: &EnvironmentId,
        session_id: Option<&SessionId>,
        looked: &mut CommandFolders,
        folders: BTreeSet<VfsWorkspaceId>,
        need: SyncNeed,
        refused: bool,
    ) -> Result<BTreeSet<VfsWorkspaceId>, EnvironmentRegistryError> {
        let mut late = folders;
        // The connection, and the revision that the folder needs.
        let wanted: BTreeMap<_, _> = looked
            .folders
            .iter()
            .filter(|folder| late.contains(&folder.workspace_id) && !self.is_stuck(folder))
            .map(|folder| {
                let wanted = (folder.connection, folder.head_revision);
                (folder.workspace_id.clone(), wanted)
            })
            .collect();
        if wanted.is_empty() {
            return Ok(late);
        }
        let mut changed = self.changes.subscribe(
            self.universe_id,
            ChangeKind::EnvironmentSync,
            environment_id.as_str(),
        );
        let started = Instant::now();
        let ids: Vec<_> = wanted.keys().cloned().collect();
        let mut open = self.store.request_sync(environment_id, &ids, need).await?;
        loop {
            changed.borrow_and_update();
            *looked = self.look(environment_id, session_id).await?;
            open.retain(|id, request| {
                let (connection, revision) = wanted[id];
                let mut folders = looked.folders.iter();
                let folder = folders.find(|folder| folder.connection == connection);
                let Some(folder) = folder else {
                    // Nobody relies on a connection that has ended.
                    late.remove(id);
                    return false;
                };
                let saved = folder.completed >= *request;
                let answered = saved || folder.failed >= *request;
                let has_it = match need {
                    SyncNeed::Save => saved,
                    // Also if something in it could not be saved.
                    SyncNeed::Use => {
                        let has_revision = |(_, has)| has >= revision;
                        folder.synced.is_some_and(has_revision)
                            && (!refused || saved || answered && !folder.has_failed())
                    }
                };
                if has_it {
                    late.remove(id);
                }
                !answered && !has_it
            });
            let left = self.wait.saturating_sub(started.elapsed());
            if open.is_empty() || left.is_zero() {
                return Ok(late);
            }
            wait_for_change(&mut changed, FALLBACK.min(left)).await;
        }
    }

    /// Waiting would not help: the last sync has failed and nothing has changed since,
    /// or somebody has been waiting for one for too long already. A folder that was never
    /// complete is always tried again, because nothing runs without it.
    fn is_stuck(&self, folder: &CommandFolder) -> bool {
        folder.synced.is_some()
            && (folder.failed_revision == Some(folder.head_revision)
                || folder.request_age.is_some_and(|age| age > self.wait))
    }

    /// What the caller of a tool that starts nothing has to know, such as a file tool.
    pub(crate) async fn news(
        &self,
        environment_id: &EnvironmentId,
        session_id: Option<&SessionId>,
        folders: &ReadyFolders,
    ) -> Vec<String> {
        let mut sentences = folders.outdated.clone();
        let Some(session_id) = session_id.filter(|_| folders.any) else {
            return sentences;
        };
        if folders.heard_notice == Some(folders.last_notice) && !folders.point_there {
            return sentences;
        }
        let notices = self
            .store
            .hear_notices(
                environment_id,
                session_id,
                folders.heard_notice,
                folders.last_notice,
                folders.point_there,
            )
            .await;
        match notices {
            Ok(notices) => {
                sentences.extend(notice_sentences(&notices));
                sentences.extend(folders.point_there.then(|| WHERE_TO_LOOK.to_owned()));
            }
            // The command has run, and the session hears it with the next one.
            Err(error) => {
                tracing::warn!(%environment_id, %error, "could not read the notices of connected folders");
            }
        }
        sentences
    }
}

pub(super) fn ids_of(
    looked: &CommandFolders,
    which: impl Fn(&CommandFolder) -> bool,
) -> BTreeSet<VfsWorkspaceId> {
    let folders = looked.folders.iter().filter(|folder| which(folder));
    folders.map(|folder| folder.workspace_id.clone()).collect()
}
