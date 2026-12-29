//! Contents of files, from the machine into the store and back.
//!
//! They go through in batches of a few megabytes, and large files in parts of that
//! size. Several of them are under way at once, because each waits for the distance
//! to the machine. How many, all syncs of the process share: see
//! [`TransferLimits`].

use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::Arc,
};

use async_trait::async_trait;
use environment_protocol::{
    bytes::ByteChunk,
    data::folder::{ContentPart, FolderContent, WantedContent},
    paths::{ContentDigest, TreePath},
};
use futures_util::{
    FutureExt as _, StreamExt as _, TryStreamExt as _,
    future::BoxFuture,
    stream::{self, FuturesOrdered, FuturesUnordered},
};
use harness::{
    BlobRef,
    storage::{BlobSource, BlobStore, BlobStoreError},
};
use sha2::{Digest as _, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{entry::blob_of, error::SyncFailure, remote::Machine};

/// Bytes of one message, if the daemon allows as many.
const BATCH_BYTES: u64 = 4 * 1024 * 1024;
/// Most messages with contents that one sync has under way at once, and one large
/// file.
const BATCHES_IN_FLIGHT: usize = 4;
const PARTS_IN_FLIGHT: usize = 6;
/// Contents that all syncs of a process have in memory, besides one message of
/// each.
const SHARED_BYTES: usize = 64 * 1024 * 1024;
/// Large files that all syncs of a process transfer at once in one direction, besides
/// one of each. An upload into the object store holds up to 25 MB.
const LARGE_FILES: usize = 4;
/// Blobs that are kept alive with one call.
const RETAIN_BATCH: usize = 500;
const RETAIN_IN_FLIGHT: usize = 16;

/// What the syncs of a process share, so that they cannot fill its memory. Make one, and
/// give it to every [`WorkspaceSync`](crate::WorkspaceSync).
///
/// No sync waits for another one: it has always one message and one large file under
/// way, and more of them only as long as there is room. So a slow machine does not hold
/// up the others.
#[derive(Clone, Debug)]
pub struct TransferLimits {
    /// Counts bytes.
    shared: Arc<Semaphore>,
    fetched: Arc<Semaphore>,
    sent: Arc<Semaphore>,
}

impl Default for TransferLimits {
    fn default() -> Self {
        Self {
            shared: Arc::new(Semaphore::new(SHARED_BYTES)),
            fetched: Arc::new(Semaphore::new(LARGE_FILES)),
            sent: Arc::new(Semaphore::new(LARGE_FILES)),
        }
    }
}

/// The large files of one sync, in one direction.
pub(crate) struct LargeFiles {
    own: Arc<Semaphore>,
    shared: Arc<Semaphore>,
}

/// One large file, until it is dropped.
pub(crate) struct Turn {
    _permit: OwnedSemaphorePermit,
}

impl LargeFiles {
    fn new(shared: &Arc<Semaphore>) -> Self {
        Self {
            own: Arc::new(Semaphore::new(1)),
            shared: shared.clone(),
        }
    }

    /// `None` only while another large file of the same sync is under way.
    fn try_turn(&self) -> Option<Turn> {
        let free = |turns: &Arc<Semaphore>| turns.clone().try_acquire_owned().ok();
        let _permit = free(&self.own).or_else(|| free(&self.shared))?;
        Some(Turn { _permit })
    }

    /// Waits for the same sync at most.
    async fn turn(&self) -> Turn {
        match self.try_turn() {
            Some(turn) => turn,
            None => {
                let own = self.own.clone().acquire_owned().await;
                let _permit = own.expect("it is never closed");
                Turn { _permit }
            }
        }
    }
}

/// Room for one message, until it is dropped.
pub(crate) struct Room {
    _permit: Option<OwnedSemaphorePermit>,
}

impl TransferLimits {
    /// Leaves nothing for others, for tests.
    #[doc(hidden)]
    pub fn take_all(&self) -> impl Sized + use<> {
        let all = |semaphore: &Arc<Semaphore>, count: usize| {
            let permits = semaphore.clone().try_acquire_many_owned(count as u32);
            permits.expect("nobody uses them")
        };
        (
            all(&self.shared, SHARED_BYTES),
            all(&self.fetched, LARGE_FILES),
            all(&self.sent, LARGE_FILES),
        )
    }

    /// For one sync: what it fetches, and what it sends.
    pub(crate) fn large_files(&self) -> (LargeFiles, LargeFiles) {
        (LargeFiles::new(&self.fetched), LargeFiles::new(&self.sent))
    }

    /// Room for another message, if there is any besides `under_way` of the same
    /// sync.
    pub(crate) fn room(&self, under_way: usize, bytes: u64) -> Option<Room> {
        let _permit = if under_way == 0 {
            None
        } else {
            let bytes = u32::try_from(bytes).ok()?;
            Some(self.shared.clone().try_acquire_many_owned(bytes).ok()?)
        };
        Some(Room { _permit })
    }
}

/// One content, and the files on the machine that have it.
struct Wanted {
    digest: ContentDigest,
    size_bytes: u64,
    paths: Vec<TreePath>,
}

pub(crate) fn batch_bytes(machine: &Machine<'_>) -> u64 {
    machine.ceilings.max_content_bytes.min(BATCH_BYTES)
}

/// Make sure that the store has these contents and keeps them until something refers
/// to them. Returns those that it does not have afterwards: no file on the machine has them
/// any more, or not with this size.
pub(crate) async fn take(
    machine: &Machine<'_>,
    blobs: &dyn BlobStore,
    files: impl IntoIterator<Item = (TreePath, ContentDigest, u64)>,
) -> Result<HashSet<(ContentDigest, u64)>, SyncFailure> {
    let mut contents: BTreeMap<([u8; 32], u64), Wanted> = BTreeMap::new();
    for (path, digest, size_bytes) in files {
        contents
            .entry((*digest.sha256(), size_bytes))
            .or_insert_with(|| Wanted {
                digest,
                size_bytes,
                paths: Vec::new(),
            })
            .paths
            .push(path);
    }
    let mut gone = HashSet::new();
    let mut wanted = Vec::new();
    let mut contents = contents.into_values();
    loop {
        let batch: Vec<Wanted> = contents.by_ref().take(RETAIN_BATCH).collect();
        if batch.is_empty() {
            break;
        }
        let refs: Vec<BlobRef> = batch
            .iter()
            .map(|content| blob_of(&content.digest))
            .collect();
        for (content, stored) in batch.into_iter().zip(retain(blobs, &refs).await?) {
            match stored {
                None => wanted.push(content),
                Some(bytes) if bytes == content.size_bytes => {}
                // Nobody could write a file with this size and this content.
                Some(_) => {
                    gone.insert((content.digest, content.size_bytes));
                }
            }
        }
    }
    // A file that changed meanwhile may have a twin that has not.
    while !wanted.is_empty() {
        let mut again = Vec::new();
        for mut content in fetch(machine, blobs, wanted).await? {
            content.paths.remove(0);
            if content.paths.is_empty() {
                gone.insert((content.digest, content.size_bytes));
            } else {
                again.push(content);
            }
        }
        wanted = again;
    }
    Ok(gone)
}

/// Keep blobs alive. Returns the length of each, and `None` for one that the store
/// does not have.
pub(crate) async fn retain(
    blobs: &dyn BlobStore,
    refs: &[BlobRef],
) -> Result<Vec<Option<u64>>, SyncFailure> {
    match blobs.retain_blobs(refs).await {
        Ok(lengths) => Ok(lengths.into_iter().map(Some).collect()),
        // The call says only that one is missing.
        Err(BlobStoreError::NotFound { .. }) => Ok(stream::iter(refs.to_vec())
            .map(|blob| async move {
                match blobs.retain_blobs(&[blob]).await {
                    Ok(lengths) => Ok(lengths.first().copied()),
                    Err(BlobStoreError::NotFound { .. }) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .buffered(RETAIN_IN_FLIGHT)
            .try_collect()
            .await?),
        Err(error) => Err(error.into()),
    }
}

/// Read each content from its first path and store it. Returns those that the
/// file does not have any more.
async fn fetch(
    machine: &Machine<'_>,
    blobs: &dyn BlobStore,
    wanted: Vec<Wanted>,
) -> Result<Vec<Wanted>, SyncFailure> {
    let mut batches = batches(machine, wanted, |content| content.size_bytes);
    // The small ones do not wait for a turn.
    batches.sort_by_key(|batch| matches!(batch, Batch::Large(_)));
    let mut batches = VecDeque::from(batches);
    let mut under_way = FuturesUnordered::new();
    let mut changed = Vec::new();
    loop {
        while under_way.len() < BATCHES_IN_FLIGHT
            && let Some(batch) = batches.pop_front()
        {
            let bytes = batch.message_bytes(machine, |content| content.size_bytes);
            let room = machine.limits.room(under_way.len(), bytes);
            let turn = match batch {
                Batch::Small(_) => Some(None),
                Batch::Large(_) => machine.fetched.try_turn().map(Some),
            };
            let (Some(room), Some(turn)) = (room, turn) else {
                batches.push_front(batch);
                break;
            };
            under_way.push(async move {
                let _held = (room, turn);
                match batch {
                    Batch::Small(contents) => fetch_small(machine, blobs, contents).await,
                    Batch::Large(content) => fetch_large(machine, blobs, content).await,
                }
            });
        }
        match under_way.next().await {
            Some(done) => changed.extend(done?),
            None => return Ok(changed),
        }
    }
}

async fn fetch_small(
    machine: &Machine<'_>,
    blobs: &dyn BlobStore,
    mut contents: Vec<Wanted>,
) -> Result<Vec<Wanted>, SyncFailure> {
    let mut changed = Vec::new();
    while !contents.is_empty() {
        let files = contents
            .iter()
            .map(|content| WantedContent {
                path: content.paths[0].clone(),
                digest: content.digest,
                offset: 0,
            })
            .collect();
        let answers = machine.read_content(files, batch_bytes(machine)).await?;
        let mut stored = Vec::new();
        let rest = contents.split_off(answers.len());
        for (content, answer) in contents.into_iter().zip(answers) {
            match answer {
                FolderContent::Data {
                    data,
                    truncated: false,
                } if Sha256::digest(data.as_slice())[..] == content.digest.sha256()[..]
                    && data.len() as u64 == content.size_bytes =>
                {
                    stored.push(data.into_inner());
                }
                _ => changed.push(content),
            }
        }
        if !stored.is_empty() {
            blobs.put_many(stored).await?;
        }
        contents = rest;
    }
    Ok(changed)
}

async fn fetch_large(
    machine: &Machine<'_>,
    blobs: &dyn BlobStore,
    content: Wanted,
) -> Result<Vec<Wanted>, SyncFailure> {
    let mut source = MachineFile {
        machine,
        content: &content,
        next: 0,
        parts: FuturesOrdered::new(),
        part: Vec::new().into_iter(),
        taken: 0,
        hash: Some(Sha256::new()),
        failure: None,
        changed: false,
    };
    let stored = blobs
        .put_stream(&blob_of(&content.digest), content.size_bytes, &mut source)
        .await;
    if let Some(failure) = source.failure {
        return Err(failure);
    }
    // Without its hash nobody knows whether the file or the store is to blame. The
    // next sync does.
    let is_unsure = source.hash.is_none() && source.taken == content.size_bytes;
    if source.changed || (stored.is_err() && is_unsure) {
        drop(source);
        return Ok(vec![content]);
    }
    stored?;
    Ok(Vec::new())
}

/// A large file on the machine, read in parts, and several of them ahead. Remembers
/// why it ended, because the store only knows that it did.
struct MachineFile<'a> {
    machine: &'a Machine<'a>,
    content: &'a Wanted,
    /// Where the next part begins that nobody has asked for.
    next: u64,
    parts: FuturesOrdered<BoxFuture<'a, Result<Vec<u8>, NoPart>>>,
    /// What is left of the last part.
    part: std::vec::IntoIter<u8>,
    taken: u64,
    /// `None` if the store has the beginning from an earlier attempt.
    hash: Option<Sha256>,
    failure: Option<SyncFailure>,
    changed: bool,
}

enum NoPart {
    Changed,
    Failed(SyncFailure),
}

impl MachineFile<'_> {
    fn read_ahead(&mut self) {
        let size = self.content.size_bytes;
        while self.next < size && self.parts.len() < PARTS_IN_FLIGHT {
            let length = batch_bytes(self.machine).min(size - self.next);
            let Some(room) = self.machine.limits.room(self.parts.len(), length) else {
                return;
            };
            let (machine, offset) = (self.machine, self.next);
            let file = WantedContent {
                path: self.content.paths[0].clone(),
                digest: self.content.digest,
                offset,
            };
            self.next += length;
            let part = async move {
                let _room = room;
                let answers = machine.read_content(vec![file], length).await;
                match answers.map_err(NoPart::Failed)?.pop() {
                    Some(FolderContent::Data { data, truncated })
                        if data.len() as u64 == length && truncated == (offset + length < size) =>
                    {
                        Ok(data.into_inner())
                    }
                    _ => Err(NoPart::Changed),
                }
            };
            self.parts.push_back(part.boxed());
        }
    }

    fn stop(&mut self) -> BlobStoreError {
        self.parts.clear();
        BlobStoreError::Store {
            message: "the file on the machine cannot be read to its end".to_owned(),
        }
    }
}

#[async_trait]
impl BlobSource for MachineFile<'_> {
    async fn skip(&mut self, bytes: u64) -> Result<bool, BlobStoreError> {
        if self.taken > 0 || bytes > self.content.size_bytes {
            return Ok(false);
        }
        (self.next, self.taken, self.hash) = (bytes, bytes, None);
        Ok(true)
    }

    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, BlobStoreError> {
        if self.part.len() == 0 {
            self.read_ahead();
            match self.parts.next().await {
                Some(Ok(part)) => self.part = part.into_iter(),
                Some(Err(NoPart::Failed(failure))) => {
                    self.failure = Some(failure);
                    return Err(self.stop());
                }
                Some(Err(NoPart::Changed)) => {
                    self.changed = true;
                    return Err(self.stop());
                }
                None => return Ok(Vec::new()),
            }
            // While the store writes this one.
            self.read_ahead();
        }
        let rest = self.part.as_slice();
        let chunk = rest[..rest.len().min(max_bytes)].to_vec();
        self.part.nth(chunk.len() - 1);
        self.taken += chunk.len() as u64;
        if let Some(hash) = &mut self.hash {
            hash.update(&chunk);
            let is_whole = self.taken == self.content.size_bytes;
            if is_whole && hash.clone().finalize()[..] != self.content.digest.sha256()[..] {
                self.changed = true;
                return Err(self.stop());
            }
        }
        Ok(chunk)
    }
}

/// A content that the machine needs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Needed {
    pub(crate) digest: ContentDigest,
    pub(crate) size_bytes: u64,
    /// The machine has everything before it.
    pub(crate) begins_at: u64,
}

/// Send contents to the machine, one message after the other, but several parts of a
/// large one at once.
pub(crate) async fn send(
    machine: &Machine<'_>,
    blobs: &dyn BlobStore,
    contents: Vec<Needed>,
) -> Result<(), SyncFailure> {
    for batch in batches(machine, contents, |content| content.size_bytes) {
        match batch {
            Batch::Small(contents) => {
                let refs: Vec<BlobRef> = contents
                    .iter()
                    .map(|content| blob_of(&content.digest))
                    .collect();
                let data = blobs.read_many_once(&refs).await?;
                let parts = contents
                    .iter()
                    .zip(data)
                    .map(|(content, data)| part(content, 0, data))
                    .collect();
                machine.write_content(parts).await?;
            }
            Batch::Large(content) => send_large(machine, blobs, content).await?,
        }
    }
    Ok(())
}

async fn send_large(
    machine: &Machine<'_>,
    blobs: &dyn BlobStore,
    content: Needed,
) -> Result<(), SyncFailure> {
    let _turn = machine.sent.turn().await;
    let mut offset = content.begins_at.min(content.size_bytes);
    let mut source = blobs
        .open_blob_at(&blob_of(&content.digest), offset)
        .await?;
    let mut under_way = FuturesUnordered::new();
    loop {
        while offset < content.size_bytes && under_way.len() < PARTS_IN_FLIGHT {
            let length = batch_bytes(machine).min(content.size_bytes - offset);
            let Some(room) = machine.limits.room(under_way.len(), length) else {
                break;
            };
            // The store hands out what it has, often less than a message.
            let mut data = Vec::with_capacity(length as usize);
            while (data.len() as u64) < length {
                let chunk = source.read_chunk(length as usize - data.len()).await?;
                if chunk.is_empty() {
                    return Err(SyncFailure::Storage(format!(
                        "{} ended after {} of {} bytes",
                        content.digest,
                        offset + data.len() as u64,
                        content.size_bytes
                    )));
                }
                data.extend(chunk);
            }
            let part = part(&content, offset, data);
            offset += length;
            under_way.push(async move {
                let _room = room;
                machine.write_content(vec![part]).await
            });
        }
        match under_way.next().await {
            Some(sent) => sent?,
            None => return Ok(()),
        }
    }
}

fn part(content: &Needed, offset: u64, data: Vec<u8>) -> ContentPart {
    ContentPart {
        digest: content.digest,
        size_bytes: content.size_bytes,
        offset,
        data: ByteChunk::from(data),
    }
}

enum Batch<T> {
    /// Together in one message.
    Small(Vec<T>),
    /// Too large for one message.
    Large(T),
}

impl<T> Batch<T> {
    /// What one message of it holds.
    fn message_bytes(&self, machine: &Machine<'_>, size: impl Fn(&T) -> u64) -> u64 {
        match self {
            Self::Small(contents) => contents.iter().map(size).sum(),
            Self::Large(_) => batch_bytes(machine),
        }
    }
}

fn batches<T>(machine: &Machine<'_>, contents: Vec<T>, size: impl Fn(&T) -> u64) -> Vec<Batch<T>> {
    let max_bytes = batch_bytes(machine);
    let max_count = machine.ceilings.max_page_entries as usize;
    let mut batches = Vec::new();
    let mut small = Vec::new();
    let mut bytes = 0;
    for content in contents {
        let size = size(&content);
        if size > max_bytes {
            batches.push(Batch::Large(content));
            continue;
        }
        if bytes + size > max_bytes || small.len() == max_count {
            batches.push(Batch::Small(std::mem::take(&mut small)));
            bytes = 0;
        }
        bytes += size;
        small.push(content);
    }
    if !small.is_empty() {
        batches.push(Batch::Small(small));
    }
    batches
}
