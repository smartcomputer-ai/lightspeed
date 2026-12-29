use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use futures_util::TryStreamExt as _;
use harness::{
    BlobRef,
    storage::{BlobSource, BlobStoreError},
};
use object_store::{
    MultipartUpload, ObjectStore, ObjectStoreExt, PutPayload, path::Path as ObjectPath,
};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::{
    PgStore, PgStoreConfig,
    shared::{blob_sql_error, blob_store_error, object_store_error, sha256_hex},
};

/// Wait for admitted uploads before clearing a universe's object namespace.
/// Hold the transaction until object cleanup and universe finalization finish.
/// The deletion fence itself deliberately does not acquire this lock.
pub async fn lock_universe_objects_for_deletion(
    pool: &sqlx::PgPool,
    universe_id: Uuid,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, crate::PgStoreError> {
    let mut guard = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("universe-objects/{universe_id}"))
        .execute(&mut *guard)
        .await?;
    Ok(guard)
}

impl PgStore {
    /// Make an object and its row in the catalog.
    ///
    /// Nobody finds an object without a row again. So this goes on if the caller is
    /// dropped, and if it fails, the object is removed. That it could not be made is
    /// no proof that it is not there: the answer can be lost.
    pub(crate) async fn make_object(
        &self,
        blob_ref: &BlobRef,
        byte_len: i64,
        key: String,
        make: impl Future<Output = Result<object_store::PutResult, BlobStoreError>> + Send + 'static,
    ) -> Result<(), BlobStoreError> {
        let (store, blob_ref) = (self.clone(), blob_ref.clone());
        let made = tokio::spawn(async move {
            // If this fails, nothing was made.
            let guard = store
                .object_write_guard_for(&key)
                .await
                .map_err(|error| blob_store_error("admit object upload", error))?;
            let published = async {
                let put = make.await?;
                store
                    .publish_object(guard, &blob_ref, byte_len, key.clone(), put)
                    .await
            };
            let published = published.await;
            if published.is_err() {
                tokio::spawn(store.remove_unpublished(blob_ref, key));
            }
            published
        });
        made.await
            .unwrap_or_else(|error| Err(failure(error.to_string())))
    }

    /// Tries it for a while.
    pub(crate) async fn remove_unpublished(self, blob_ref: BlobRef, key: String) {
        let mut pause = Duration::from_secs(1);
        loop {
            match self.remove_object_without_row(&blob_ref, &key).await {
                Ok(()) => return,
                Err(error) if pause > MAX_REMOVAL_PAUSE => {
                    tracing::warn!(%key, %error, "could not delete unused CAS upload");
                    return;
                }
                Err(_) => tokio::time::sleep(pause).await,
            }
            pause *= 2;
        }
    }

    /// Removes the object at `key`, unless the row of its content refers to it. Fails
    /// while it is not known whether there will be such a row.
    #[doc(hidden)]
    pub async fn remove_object_without_row(
        &self,
        blob_ref: &BlobRef,
        key: &str,
    ) -> Result<(), BlobStoreError> {
        let sql = |error| blob_sql_error("look for the row of an object", error);
        // An upload whose connection was lost can still be committing. It holds this
        // lock until then.
        let mut transaction = self.pool.begin().await.map_err(sql)?;
        let is_over: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(key_lock(key))
                .fetch_one(&mut *transaction)
                .await
                .map_err(sql)?;
        if !is_over {
            return Err(failure("the upload has not ended"));
        }
        let is_published: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM cas_blobs
             WHERE universe_id = $1 AND digest = $2 AND object_key = $3)",
        )
        .bind(self.config.universe_id)
        .bind(sha256_hex(blob_ref)?)
        .bind(key)
        .fetch_one(&mut *transaction)
        .await
        .map_err(sql)?;
        transaction.commit().await.map_err(sql)?;
        if is_published {
            return Ok(());
        }
        let removed = self.delete_blob_objects(&[key.to_owned()]).await;
        match removed.failures.into_iter().next() {
            Some((_, error)) => Err(failure(error)),
            None => Ok(()),
        }
    }

    /// As [`Self::object_write_guard`], and until the transaction has ended, others can
    /// tell that the object with this key may still get its row.
    async fn object_write_guard_for(
        &self,
        key: &str,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, crate::PgStoreError> {
        let mut guard = self.object_write_guard().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(key_lock(key))
            .execute(&mut *guard)
            .await?;
        Ok(guard)
    }

    /// Keep the upload and its catalog publication ahead of final deletion.
    /// Admission is checked after locking, so a waiter cannot upload into an
    /// already swept namespace. Catalog writes use this same transaction.
    pub(crate) async fn object_write_guard(
        &self,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, crate::PgStoreError> {
        let mut guard = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
            .bind(format!("universe-objects/{}", self.config.universe_id))
            .execute(&mut *guard)
            .await?;
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM universes WHERE universe_id = $1 AND deleting_at_ms IS NULL)",
        )
        .bind(self.config.universe_id)
        .fetch_one(&mut *guard)
        .await?;
        if !active {
            return Err(crate::PgStoreError::Store {
                message: format!("unknown universe: {}", self.config.universe_id),
            });
        }
        Ok(guard)
    }

    pub(crate) async fn put_object(
        &self,
        key: &str,
        bytes: Vec<u8>,
    ) -> Result<object_store::PutResult, BlobStoreError> {
        let object_store = self
            .object_store
            .as_ref()
            .ok_or_else(|| BlobStoreError::Store {
                message: format!(
                    "blob exceeds inline threshold ({} bytes) but no object store is configured",
                    self.config.inline_threshold_bytes
                ),
            })?;
        object_store
            .put(&ObjectPath::from(key), PutPayload::from(bytes))
            .await
            .map_err(|error| object_store_error("put object", key, error))
    }

    pub(crate) async fn get_object(
        &self,
        key: &str,
        blob_ref: &BlobRef,
    ) -> Result<Vec<u8>, BlobStoreError> {
        let object_store = self
            .object_store
            .as_ref()
            .ok_or_else(|| BlobStoreError::Store {
                message: format!(
                    "blob '{blob_ref}' is object-backed but no object store is configured"
                ),
            })?;
        match object_store.get(&ObjectPath::from(key)).await {
            Ok(result) => result
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .map_err(|error| object_store_error("read object body", key, error)),
            Err(object_store::Error::NotFound { .. }) => Err(BlobStoreError::NotFound {
                blob_ref: blob_ref.clone(),
            }),
            Err(error) => Err(object_store_error("get object", key, error)),
        }
    }
}

fn key_lock(key: &str) -> String {
    format!("object/{key}")
}

pub(crate) fn direct_blob_key(
    config: &PgStoreConfig,
    blob_ref: &BlobRef,
) -> Result<String, BlobStoreError> {
    let digest = sha256_hex(blob_ref)?;
    let prefix = &digest[..2];
    Ok(prefixed_key(
        config,
        &format!(
            "universes/{}/cas/blobs/sha256/{prefix}/{digest}/{}.bin",
            config.universe_id,
            Uuid::new_v4().simple()
        ),
    ))
}

fn prefixed_key(config: &PgStoreConfig, suffix: &str) -> String {
    prefix_key(&config.object_prefix, suffix)
}

fn prefix_key(object_prefix: &str, suffix: &str) -> String {
    let prefix = object_prefix.trim_matches('/');
    if prefix.is_empty() {
        suffix.to_owned()
    } else {
        format!("{prefix}/{suffix}")
    }
}

/// Object-store prefix under which every CAS object of one universe lives,
/// including the deployment's configured object prefix. Universe deletion
/// clears it wholesale so objects whose rows were already swept, or whose
/// deletion failed after the row went, do not outlive the universe.
pub fn universe_cas_object_prefix(object_prefix: &str, universe_id: Uuid) -> String {
    prefix_key(object_prefix, &format!("universes/{universe_id}/cas/"))
}

/// Delete every object under `prefix`; returns how many were removed.
pub async fn delete_objects_under_prefix(
    object_store: &dyn ObjectStore,
    prefix: &str,
) -> Result<u64, object_store::Error> {
    let prefix = ObjectPath::from(prefix.trim_end_matches('/'));
    let mut listing = object_store.list(Some(&prefix));
    let mut deleted = 0u64;
    while let Some(meta) = listing.try_next().await? {
        match object_store.delete(&meta.location).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => deleted += 1,
            Err(error) => return Err(error),
        }
    }
    Ok(deleted)
}

/// An object without a row is given up after pauses of about 8 minutes in all.
const MAX_REMOVAL_PAUSE: Duration = Duration::from_secs(4 * 60);

/// Bytes that a source hands over at once.
const CHUNK_BYTES: usize = 256 * 1024;
const PART_BYTES: usize = 8 * 1024 * 1024;
/// Parts that are written while the next one is read.
const PARTS_IN_FLIGHT: usize = 2;
/// Uploads that wait for their source to come back, in this process. Each holds up to
/// one part in memory.
const MAX_PAUSED: usize = 16;
const MAX_PAUSE: Duration = Duration::from_secs(10 * 60);

/// A large content on its way into the object store. Nobody sees the object before
/// [`Self::complete`]. If it is dropped, its parts are removed.
pub(crate) struct Upload {
    pub(crate) key: String,
    size: u64,
    hash: Sha256,
    /// Everything up to here was taken from the source.
    length: u64,
    part_bytes: usize,
    part: Vec<u8>,
    /// They go on while an upload is paused.
    parts: JoinSet<object_store::Result<()>>,
    /// A part is missing, so it cannot go on.
    broken: bool,
    multipart: Option<Box<dyn MultipartUpload>>,
}

impl Drop for Upload {
    fn drop(&mut self) {
        if let Some(mut multipart) = self.multipart.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = multipart.abort().await;
            });
        }
    }
}

impl Upload {
    async fn begin(
        store: &dyn ObjectStore,
        key: String,
        size: u64,
    ) -> Result<Self, BlobStoreError> {
        if size > 1024_u64.pow(4) {
            return Err(failure("streamed blob exceeds one TiB limit"));
        }
        let multipart = store
            .put_multipart(&ObjectPath::from(key.as_str()))
            .await
            .map_err(|error| object_store_error("begin multipart blob", &key, error))?;
        Ok(Self {
            key,
            size,
            hash: Sha256::new(),
            length: 0,
            // All of the same size, and fewer than 10,000 up to one TiB.
            part_bytes: PART_BYTES.max(size.div_ceil(9000) as usize),
            part: Vec::new(),
            parts: JoinSet::new(),
            broken: false,
            multipart: Some(multipart),
        })
    }

    /// Takes everything that is left in the source, and checks its digest. It can be
    /// called again after it failed or was dropped, with a source that goes on where
    /// the last one stopped.
    async fn take(
        &mut self,
        expected: &BlobRef,
        source: &mut dyn BlobSource,
    ) -> Result<(), BlobStoreError> {
        loop {
            while self.part.len() >= self.part_bytes {
                self.wait_for_parts(PARTS_IN_FLIGHT - 1).await?;
                let rest = self.part.split_off(self.part_bytes);
                let part = std::mem::replace(&mut self.part, rest);
                self.write_part(part);
            }
            let chunk = source.read_chunk(CHUNK_BYTES).await?;
            if chunk.is_empty() {
                break;
            }
            if chunk.len() > CHUNK_BYTES || self.length + chunk.len() as u64 > self.size {
                self.broken = true;
                return Err(failure("blob stream exceeded size/chunk limit"));
            }
            self.length += chunk.len() as u64;
            self.hash.update(&chunk);
            self.part.extend(chunk);
        }
        let digest = BlobRef::from_sha256(self.hash.clone().finalize().into());
        if self.length != self.size || digest != *expected {
            self.broken = true;
            return Err(failure("blob stream length/digest mismatch"));
        }
        Ok(())
    }

    /// Makes the object, once everything was taken.
    pub(crate) async fn complete(mut self) -> Result<object_store::PutResult, BlobStoreError> {
        if !self.part.is_empty() {
            let part = std::mem::take(&mut self.part);
            self.write_part(part);
        }
        self.wait_for_parts(0).await?;
        let multipart = self.multipart.as_mut().expect("completed only once");
        let result = multipart
            .complete()
            .await
            .map_err(|error| object_store_error("complete multipart blob", &self.key, error))?;
        self.multipart = None;
        Ok(result)
    }

    fn write_part(&mut self, part: Vec<u8>) {
        let multipart = self.multipart.as_mut().expect("not completed yet");
        self.parts.spawn(multipart.put_part(part.into()));
    }

    async fn wait_for_parts(&mut self, most: usize) -> Result<(), BlobStoreError> {
        while self.parts.len() > most {
            let error = match self.parts.join_next().await {
                Some(Ok(Ok(()))) => continue,
                Some(Ok(Err(error))) => object_store_error("upload blob part", &self.key, error),
                Some(Err(error)) => failure(error.to_string()),
                None => break,
            };
            self.broken = true;
            return Err(error);
        }
        Ok(())
    }
}

fn failure(message: impl Into<String>) -> BlobStoreError {
    BlobStoreError::Store {
        message: message.into(),
    }
}

type UploadKey = (Uuid, BlobRef);

/// Uploads whose source was lost before its end, such as a machine that lost its
/// connection. A large file does not begin again each time.
static PAUSED: LazyLock<Mutex<HashMap<UploadKey, (Instant, Upload)>>> =
    LazyLock::new(Mutex::default);

fn paused() -> MutexGuard<'static, HashMap<UploadKey, (Instant, Upload)>> {
    PAUSED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An upload that is kept for a while if its source is lost, also if the caller is
/// dropped.
pub(crate) struct ResumableUpload {
    key: UploadKey,
    upload: Option<Upload>,
}

impl ResumableUpload {
    /// Goes on with an earlier one if there is one and the source can.
    pub(crate) async fn begin(
        store: &dyn ObjectStore,
        universe_id: Uuid,
        expected: &BlobRef,
        size: u64,
        object_key: String,
        source: &mut dyn BlobSource,
    ) -> Result<Self, BlobStoreError> {
        let key = (universe_id, expected.clone());
        let earlier = paused().remove(&key).map(|(_, upload)| upload);
        let mut upload = earlier.filter(|upload| upload.size == size);
        if let Some(earlier) = &upload
            && !source.skip(earlier.length).await?
        {
            upload = None;
        }
        let upload = match upload {
            Some(upload) => upload,
            None => Upload::begin(store, object_key, size).await?,
        };
        Ok(Self {
            key,
            upload: Some(upload),
        })
    }

    pub(crate) async fn take(
        mut self,
        expected: &BlobRef,
        source: &mut dyn BlobSource,
    ) -> Result<Upload, BlobStoreError> {
        let upload = self.upload.as_mut().expect("taken only once");
        upload.take(expected, source).await?;
        Ok(self.upload.take().expect("the same upload"))
    }
}

impl Drop for ResumableUpload {
    fn drop(&mut self) {
        let useful = |upload: &Upload| upload.length > 0 && !upload.broken;
        let Some(upload) = self.upload.take().filter(useful) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let now = Instant::now();
        let mut waiting = paused();
        if waiting.len() >= MAX_PAUSED {
            let oldest = waiting.iter().min_by_key(|(_, (since, _))| *since);
            if let Some(key) = oldest.map(|(key, _)| key.clone()) {
                waiting.remove(&key);
            }
        }
        waiting.insert(self.key.clone(), (now, upload));
        drop(waiting);
        let key = self.key.clone();
        runtime.spawn(async move {
            tokio::time::sleep(MAX_PAUSE).await;
            let mut waiting = paused();
            // It may have gone on and paused again.
            if waiting.get(&key).is_some_and(|(since, _)| *since == now) {
                waiting.remove(&key);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes that depend on their position, from a machine that can be lost.
    struct Source {
        offset: u64,
        ends_at: u64,
        lost_at: Option<u64>,
        /// Hangs instead of failing.
        hangs: bool,
        skips: bool,
        read: u64,
    }

    impl Source {
        fn new(size: u64) -> Self {
            Self {
                offset: 0,
                ends_at: size,
                lost_at: None,
                hangs: false,
                skips: true,
                read: 0,
            }
        }
    }

    fn content(from: u64, to: u64) -> Vec<u8> {
        (from..to).map(|n| (n % 251) as u8).collect()
    }

    #[async_trait::async_trait]
    impl BlobSource for Source {
        async fn skip(&mut self, bytes: u64) -> Result<bool, BlobStoreError> {
            if self.skips {
                self.offset = bytes;
            }
            Ok(self.skips)
        }

        async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, BlobStoreError> {
            if self.lost_at.is_some_and(|at| self.offset >= at) {
                if self.hangs {
                    std::future::pending::<()>().await;
                }
                return Err(failure("the machine is lost"));
            }
            let to = self.ends_at.min(self.offset + max_bytes as u64);
            let chunk = content(self.offset, to);
            self.read += chunk.len() as u64;
            self.offset = to;
            Ok(chunk)
        }
    }

    const SIZE: u64 = 20 * 1024 * 1024 + 13;
    const LOST_AT: u64 = 17 * 1024 * 1024;

    async fn upload(
        store: &dyn ObjectStore,
        universe_id: Uuid,
        expected: &BlobRef,
        key: &str,
        source: &mut Source,
    ) -> Result<(), BlobStoreError> {
        let key = key.to_owned();
        ResumableUpload::begin(store, universe_id, expected, SIZE, key, source)
            .await?
            .take(expected, source)
            .await?
            .complete()
            .await
            .map(drop)
    }

    async fn stored(store: &dyn ObjectStore, key: &str) -> Option<BlobRef> {
        let found = store.get(&ObjectPath::from(key)).await.ok()?;
        Some(BlobRef::from_bytes(&found.bytes().await.unwrap()))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_upload_has_its_digest_or_is_not_there() {
        let store = object_store::memory::InMemory::new();
        let universe = Uuid::new_v4();
        let expected = BlobRef::from_bytes(&content(0, SIZE));
        upload(&store, universe, &expected, "right", &mut Source::new(SIZE))
            .await
            .unwrap();
        assert_eq!(stored(&store, "right").await, Some(expected.clone()));

        let wrong = BlobRef::from_bytes(b"wrong");
        for (digest, size) in [(&expected, SIZE - 1), (&expected, SIZE + 1), (&wrong, SIZE)] {
            let mut source = Source::new(size);
            upload(&store, universe, digest, "wrong", &mut source)
                .await
                .unwrap_err();
            assert_eq!(stored(&store, "wrong").await, None);
            assert!(!paused().contains_key(&(universe, digest.clone())));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_upload_goes_on_where_its_source_was_lost() {
        let store = object_store::memory::InMemory::new();
        let universe = Uuid::new_v4();
        let expected = BlobRef::from_bytes(&content(0, SIZE));
        let lost = || Source {
            lost_at: Some(LOST_AT),
            ..Source::new(SIZE)
        };
        upload(&store, universe, &expected, "a", &mut lost())
            .await
            .unwrap_err();

        // Another universe knows nothing of it.
        let mut other = Source::new(SIZE);
        upload(&store, Uuid::new_v4(), &expected, "b", &mut other)
            .await
            .unwrap();
        assert_eq!(other.read, SIZE);

        let mut back = Source::new(SIZE);
        upload(&store, universe, &expected, "c", &mut back)
            .await
            .unwrap();
        assert_eq!(back.read, SIZE - LOST_AT);
        assert_eq!(stored(&store, "a").await, Some(expected.clone()));
        assert!(!paused().contains_key(&(universe, expected.clone())));

        // A source that cannot go on begins again.
        upload(&store, universe, &expected, "d", &mut lost())
            .await
            .unwrap_err();
        let mut back = Source {
            skips: false,
            ..Source::new(SIZE)
        };
        upload(&store, universe, &expected, "e", &mut back)
            .await
            .unwrap();
        assert_eq!(back.read, SIZE);
        assert_eq!(stored(&store, "e").await, Some(expected));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_upload_that_is_dropped_goes_on_as_well() {
        let store = object_store::memory::InMemory::new();
        let universe = Uuid::new_v4();
        let expected = BlobRef::from_bytes(&content(0, SIZE));
        let mut hanging = Source {
            lost_at: Some(LOST_AT),
            hangs: true,
            ..Source::new(SIZE)
        };
        {
            let mut dropped =
                std::pin::pin!(upload(&store, universe, &expected, "a", &mut hanging));
            while paused().is_empty() && futures_util::poll!(dropped.as_mut()).is_pending() {
                tokio::time::sleep(Duration::from_millis(5)).await;
                if tokio::time::timeout(Duration::from_millis(200), dropped.as_mut())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
        let mut back = Source::new(SIZE);
        upload(&store, universe, &expected, "b", &mut back)
            .await
            .unwrap();
        assert_eq!(back.read, SIZE - LOST_AT);
        assert_eq!(stored(&store, "a").await, Some(expected));
    }

    #[test]
    fn universe_cas_prefix_contains_every_direct_blob_key() {
        let universe_id = Uuid::new_v4();
        let config = PgStoreConfig::new(universe_id)
            .with_inline_threshold_bytes(8)
            .with_object_prefix("/prefix/");
        let key = direct_blob_key(&config, &BlobRef::from_bytes(b"hello")).expect("blob key");
        let prefix = universe_cas_object_prefix("/prefix/", universe_id);
        assert_eq!(prefix, format!("prefix/universes/{universe_id}/cas/"));
        assert!(key.starts_with(&prefix));
        assert_eq!(
            universe_cas_object_prefix("", universe_id),
            format!("universes/{universe_id}/cas/")
        );
    }

    #[test]
    fn direct_blob_keys_are_scoped_by_universe() {
        let config = PgStoreConfig::new(Uuid::new_v4())
            .with_inline_threshold_bytes(8)
            .with_object_prefix("prefix");
        let blob_ref = BlobRef::from_bytes(b"hello");
        let key = direct_blob_key(&config, &blob_ref).expect("blob key");

        assert!(key.starts_with(&format!(
            "prefix/universes/{}/cas/blobs/sha256/",
            config.universe_id
        )));
        assert!(key.ends_with(".bin"));
    }
}
