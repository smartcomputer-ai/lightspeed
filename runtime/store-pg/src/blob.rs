use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};
use harness::{
    BlobRef,
    content_refs::RefStart,
    storage::{BlobEdge, BlobGraphStore, BlobInfo, BlobSource, BlobStore, BlobStoreError},
};
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};

use crate::{
    PgStore,
    object::{ResumableUpload, direct_blob_key},
    shared::{
        blob_sql_error, blob_store_error, i64_to_u64, sha256_hex, unix_now_ms, usize_to_blob_i64,
    },
};

/// Whoever inserts content that somebody else stored in the meantime touches
/// that row instead. A sweep can delete it between the two statements, so the
/// pair is retried a few times.
const PUT_RACE_ATTEMPTS: usize = 3;

/// Rows that one statement of a batch touches, inserts or reads.
const BATCH_ROWS: usize = 1_000;
/// Contents that one statement of a batch carries.
const BATCH_BYTES: usize = 8 * 1024 * 1024;
/// Contents that go to or come from the object store at the same time.
const OBJECT_CONCURRENCY: usize = 8;

/// Locks the rows in one order, so that two batches with the same content wait
/// for each other instead of deadlocking.
const TOUCH_MANY: &str = "
    WITH found AS (
        SELECT digest FROM cas_blobs
        WHERE universe_id = $1 AND digest = ANY($2::text[])
        ORDER BY digest FOR NO KEY UPDATE
    )
    UPDATE cas_blobs AS b SET touched_at_ms = GREATEST(b.touched_at_ms, $3)
    FROM found WHERE b.universe_id = $1 AND b.digest = found.digest
    RETURNING b.digest, b.byte_len";

fn put_race_exhausted(blob_ref: &BlobRef) -> BlobStoreError {
    BlobStoreError::Store {
        message: format!(
            "blob {blob_ref} was deleted concurrently {PUT_RACE_ATTEMPTS} times while being stored"
        ),
    }
}

impl PgStore {
    /// Renew the upload grace when existing refs are admitted as new input.
    /// One indexed update for the whole batch; reads never refresh grace.
    /// Missing refs fail admission, including refs still present in a cache.
    pub async fn touch_blob_refs(&self, refs: &[BlobRef]) -> Result<(), BlobStoreError> {
        self.touch_blob_refs_with_lengths(refs).await.map(|_| ())
    }

    /// [`Self::touch_blob_refs`] that also returns each stored length, in
    /// input order.
    async fn touch_blob_refs_with_lengths(
        &self,
        refs: &[BlobRef],
    ) -> Result<Vec<u64>, BlobStoreError> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let digests = refs.iter().map(sha256_hex).collect::<Result<Vec<_>, _>>()?;
        let touched: Vec<(String, i64)> = sqlx::query_as(TOUCH_MANY)
            .bind(self.config.universe_id)
            .bind(&digests)
            .bind(unix_now_ms())
            .fetch_all(&self.pool)
            .await
            .map_err(|error| blob_sql_error("refresh input blob grace", error))?;
        let touched: BTreeMap<_, _> = touched.into_iter().collect();
        refs.iter()
            .zip(digests)
            .map(|(blob_ref, digest)| match touched.get(digest) {
                Some(byte_len) => i64_to_u64(*byte_len, "blob byte length")
                    .map_err(|message| BlobStoreError::Store { message }),
                None => Err(BlobStoreError::NotFound {
                    blob_ref: blob_ref.clone(),
                }),
            })
            .collect()
    }

    /// Touch-or-insert. Existing content only moves `touched_at_ms` forward;
    /// bytes are never rewritten and objects never re-uploaded. The touch is
    /// what keeps a deduplicated write safe against a concurrent sweep: the
    /// sweep only considers blobs untouched for longer than its grace, so a
    /// ref handed out here has a fresh grace window for its holder to commit.
    async fn put_single_blob(&self, bytes: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
        self.require_active_universe()
            .await
            .map_err(|error| blob_store_error("admit blob write", error))?;
        let cache_entry = self
            .blob_cache
            .as_ref()
            .filter(|cache| cache.accepts_entry(bytes.len()))
            .map(|cache| (cache, bytes.clone()));
        let reference = self.put_single_blob_uncached(bytes).await?;
        // Populate only successful writes, and do not refill a cache evicted
        // by a fence that arrived while an admitted write was completing.
        if let Some((cache, bytes)) = cache_entry
            && crate::universe_exists(&self.pool, self.config.universe_id)
                .await
                .unwrap_or(false)
        {
            cache.insert(self.config.universe_id, &reference, &bytes);
        }
        Ok(reference)
    }

    /// Store small contents with a few statements for all of them: touch what
    /// exists, insert the rest. Contents for the object store are put one by one.
    async fn put_blob_batch(&self, blobs: Vec<Vec<u8>>) -> Result<Vec<BlobRef>, BlobStoreError> {
        self.require_active_universe()
            .await
            .map_err(|error| blob_store_error("admit blob writes", error))?;
        let mut refs = Vec::with_capacity(blobs.len());
        // Ordered, so that concurrent batches insert the same content in the same order.
        let mut inline = BTreeMap::new();
        let mut large = BTreeMap::new();
        for bytes in blobs {
            let blob_ref = BlobRef::from_bytes(&bytes);
            if bytes.len() <= self.config.inline_threshold_bytes {
                inline.insert(blob_ref.clone(), bytes);
            } else {
                large.insert(blob_ref.clone(), bytes);
            }
            refs.push(blob_ref);
        }
        stream::iter(large.into_values())
            .map(|bytes| self.put_single_blob(bytes))
            .buffer_unordered(OBJECT_CONCURRENCY)
            .try_for_each(|_| std::future::ready(Ok(())))
            .await?;

        let mut batch = Vec::new();
        let mut batch_bytes = 0;
        for (blob_ref, bytes) in inline {
            if batch.len() == BATCH_ROWS || batch_bytes + bytes.len() > BATCH_BYTES {
                self.put_inline_batch(std::mem::take(&mut batch)).await?;
                batch_bytes = 0;
            }
            batch_bytes += bytes.len();
            batch.push((blob_ref, bytes));
        }
        self.put_inline_batch(batch).await?;
        Ok(refs)
    }

    /// Small contents with a few statements for all of them, in input order.
    async fn read_blob_batch(
        &self,
        blob_refs: &[BlobRef],
        fills_cache: bool,
    ) -> Result<Vec<Vec<u8>>, BlobStoreError> {
        let mut contents: BTreeMap<BlobRef, Vec<u8>> = BTreeMap::new();
        let mut missing = BTreeSet::new();
        for blob_ref in blob_refs {
            let cached = self
                .blob_cache
                .as_ref()
                .and_then(|cache| cache.get(self.config.universe_id, blob_ref));
            match cached {
                Some(bytes) => {
                    contents.insert(blob_ref.clone(), bytes.to_vec());
                }
                None => {
                    missing.insert(blob_ref);
                }
            }
        }
        let missing: Vec<&BlobRef> = missing.into_iter().collect();
        let mut large = Vec::new();
        for batch in missing.chunks(BATCH_ROWS) {
            let digests = batch
                .iter()
                .map(|blob_ref| sha256_hex(blob_ref))
                .collect::<Result<Vec<_>, _>>()?;
            let rows: Vec<(String, Option<Vec<u8>>)> = sqlx::query_as(
                "SELECT digest, inline_bytes FROM cas_blobs
                 WHERE universe_id = $1 AND digest = ANY($2::text[])",
            )
            .bind(self.config.universe_id)
            .bind(digests)
            .fetch_all(&self.pool)
            .await
            .map_err(|error| blob_sql_error("load blobs", error))?;
            let mut rows: BTreeMap<String, Option<Vec<u8>>> = rows.into_iter().collect();
            for blob_ref in batch {
                let Some(bytes) = rows.remove(sha256_hex(blob_ref)?) else {
                    return Err(BlobStoreError::NotFound {
                        blob_ref: (*blob_ref).clone(),
                    });
                };
                let Some(bytes) = bytes else {
                    large.push((*blob_ref).clone());
                    continue;
                };
                let actual = BlobRef::from_bytes(&bytes);
                if actual != **blob_ref {
                    return Err(BlobStoreError::Store {
                        message: format!("blob hash mismatch: expected {blob_ref}, got {actual}"),
                    });
                }
                if let Some(cache) = self.blob_cache.as_ref().filter(|_| fills_cache) {
                    cache.insert(self.config.universe_id, blob_ref, &bytes);
                }
                contents.insert((*blob_ref).clone(), bytes);
            }
        }
        let large: Vec<(BlobRef, Vec<u8>)> = stream::iter(large)
            .map(|blob_ref| async move {
                let bytes = self.read_bytes(&blob_ref).await?;
                Ok((blob_ref, bytes))
            })
            .buffer_unordered(OBJECT_CONCURRENCY)
            .try_collect()
            .await?;
        contents.extend(large);
        blob_refs
            .iter()
            .map(|blob_ref| {
                contents
                    .get(blob_ref)
                    .cloned()
                    .ok_or_else(|| BlobStoreError::NotFound {
                        blob_ref: blob_ref.clone(),
                    })
            })
            .collect()
    }

    async fn put_inline_batch(
        &self,
        mut batch: Vec<(BlobRef, Vec<u8>)>,
    ) -> Result<(), BlobStoreError> {
        let cached: Vec<(BlobRef, Vec<u8>)> = match &self.blob_cache {
            Some(cache) => batch
                .iter()
                .filter(|(_, bytes)| cache.accepts_entry(bytes.len()))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        // As with single blobs, a sweep can delete a row between the statements.
        for _ in 0..PUT_RACE_ATTEMPTS {
            let now_ms = unix_now_ms();
            let digests = batch
                .iter()
                .map(|(blob_ref, _)| sha256_hex(blob_ref))
                .collect::<Result<Vec<_>, _>>()?;
            let touched: Vec<(String, i64)> = sqlx::query_as(TOUCH_MANY)
                .bind(self.config.universe_id)
                .bind(&digests)
                .bind(now_ms)
                .fetch_all(&self.pool)
                .await
                .map_err(|error| blob_sql_error("touch blobs", error))?;
            let touched: BTreeSet<String> = touched.into_iter().map(|(digest, _)| digest).collect();
            batch.retain(|(blob_ref, _)| {
                !sha256_hex(blob_ref).is_ok_and(|digest| touched.contains(digest))
            });
            if batch.is_empty() {
                break;
            }
            let mut digests = Vec::with_capacity(batch.len());
            let mut contents = Vec::with_capacity(batch.len());
            for (blob_ref, bytes) in &batch {
                digests.push(sha256_hex(blob_ref)?);
                contents.push(bytes.as_slice());
            }
            let inserted: Vec<String> = sqlx::query_scalar(
                "INSERT INTO cas_blobs (
                     universe_id, digest, byte_len, storage_kind, inline_bytes,
                     created_at_ms, touched_at_ms
                 )
                 SELECT $1, new.digest, octet_length(new.bytes), 'inline', new.bytes, $4, $4
                 FROM unnest($2::text[], $3::bytea[]) AS new (digest, bytes)
                 ORDER BY new.digest
                 ON CONFLICT DO NOTHING
                 RETURNING digest",
            )
            .bind(self.config.universe_id)
            .bind(digests)
            .bind(contents)
            .bind(now_ms)
            .fetch_all(&self.pool)
            .await
            .map_err(|error| blob_sql_error("insert inline blobs", error))?;
            let inserted: BTreeSet<String> = inserted.into_iter().collect();
            // Whatever is left was stored by somebody else: touch it as well.
            batch.retain(|(blob_ref, _)| {
                !sha256_hex(blob_ref).is_ok_and(|digest| inserted.contains(digest))
            });
            if batch.is_empty() {
                break;
            }
        }
        if let Some((blob_ref, _)) = batch.first() {
            return Err(put_race_exhausted(blob_ref));
        }
        // See `put_single_blob` for why the universe is checked again.
        if let Some(cache) = &self.blob_cache
            && !cached.is_empty()
            && crate::universe_exists(&self.pool, self.config.universe_id)
                .await
                .unwrap_or(false)
        {
            for (blob_ref, bytes) in cached {
                cache.insert(self.config.universe_id, &blob_ref, &bytes);
            }
        }
        Ok(())
    }

    async fn put_single_blob_uncached(&self, bytes: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
        let blob_ref = BlobRef::from_bytes(&bytes);
        let digest = sha256_hex(&blob_ref)?;
        let byte_len = usize_to_blob_i64(bytes.len(), "blob byte length")?;
        let now_ms = unix_now_ms();
        if self.touch_blob(digest, now_ms).await?.is_some() {
            return Ok(blob_ref);
        }

        if bytes.len() <= self.config.inline_threshold_bytes {
            for _ in 0..PUT_RACE_ATTEMPTS {
                let inserted = sqlx::query(
                    r#"
                    INSERT INTO cas_blobs (
                        universe_id,
                        digest,
                        byte_len,
                        storage_kind,
                        inline_bytes,
                        created_at_ms,
                        touched_at_ms
                    )
                    VALUES ($1, $2, $3, 'inline', $4, $5, $5)
                    ON CONFLICT DO NOTHING
                    "#,
                )
                .bind(self.config.universe_id)
                .bind(digest)
                .bind(byte_len)
                .bind(&bytes)
                .bind(now_ms)
                .execute(&self.pool)
                .await
                .map_err(|error| blob_sql_error("insert inline blob", error))?
                .rows_affected();
                if inserted == 1 || self.touch_blob(digest, now_ms).await?.is_some() {
                    return Ok(blob_ref);
                }
            }
            return Err(put_race_exhausted(&blob_ref));
        }

        let object_key = direct_blob_key(&self.config, &blob_ref)?;
        let (store, key) = (self.clone(), object_key.clone());
        let put = async move { store.put_object(&key, bytes).await };
        self.make_object(&blob_ref, byte_len, object_key, put)
            .await?;
        Ok(blob_ref)
    }

    /// Publish an upload or native copy under the same deletion guard and
    /// handle concurrent writers of the same content.
    pub(crate) async fn publish_object(
        &self,
        mut upload: sqlx::Transaction<'_, sqlx::Postgres>,
        blob_ref: &BlobRef,
        byte_len: i64,
        object_key: String,
        put_result: object_store::PutResult,
    ) -> Result<(), BlobStoreError> {
        let digest = sha256_hex(blob_ref)?;
        let now_ms = unix_now_ms();
        // Each upload has its own physical key. A delayed sweep can only
        // delete the previous incarnation, never this replacement's bytes.
        let mut stored_key = None;
        for _ in 0..PUT_RACE_ATTEMPTS {
            let inserted: Option<String> = sqlx::query_scalar(
                r#"
                INSERT INTO cas_blobs (
                    universe_id,
                    digest,
                    byte_len,
                    storage_kind,
                    object_key,
                    object_etag,
                    object_version,
                    created_at_ms,
                    touched_at_ms
                )
                VALUES ($1, $2, $3, 'object', $4, $5, $6, $7, $7)
                ON CONFLICT DO NOTHING
                RETURNING object_key
                "#,
            )
            .bind(self.config.universe_id)
            .bind(digest)
            .bind(byte_len)
            .bind(&object_key)
            .bind(put_result.e_tag.clone())
            .bind(put_result.version.clone())
            .bind(now_ms)
            .fetch_optional(&mut *upload)
            .await
            .map_err(|error| blob_sql_error("insert object blob", error))?;
            if inserted.is_some() {
                stored_key = Some(inserted);
                break;
            }
            // Another writer's row: inline storage has no object key.
            if let Some(existing) = self.touch_blob_on(&mut upload, digest, now_ms).await? {
                stored_key = Some(existing);
                break;
            }
        }
        let Some(stored_key) = stored_key else {
            return Err(put_race_exhausted(blob_ref));
        };
        if stored_key.as_deref() != Some(object_key.as_str()) {
            // Another writer won (possibly with inline storage). Only our
            // unused upload is ours to remove.
            let cleanup = self
                .delete_blob_objects(std::slice::from_ref(&object_key))
                .await;
            if !cleanup.failures.is_empty() {
                tokio::spawn(
                    self.clone()
                        .remove_unpublished(blob_ref.clone(), object_key),
                );
            }
        }
        upload
            .commit()
            .await
            .map_err(|error| blob_sql_error("commit object blob", error))?;
        Ok(())
    }

    /// Move an existing row's `touched_at_ms` forward. `None` when no row
    /// exists; otherwise the row's object key (`None` for inline storage).
    async fn touch_blob(
        &self,
        digest: &str,
        now_ms: i64,
    ) -> Result<Option<Option<String>>, BlobStoreError> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(|error| blob_sql_error("acquire blob connection", error))?;
        self.touch_blob_on(&mut connection, digest, now_ms).await
    }

    async fn touch_blob_on(
        &self,
        connection: &mut sqlx::PgConnection,
        digest: &str,
        now_ms: i64,
    ) -> Result<Option<Option<String>>, BlobStoreError> {
        sqlx::query_scalar(
            r#"
            UPDATE cas_blobs
            SET touched_at_ms = GREATEST(touched_at_ms, $3)
            WHERE universe_id = $1 AND digest = $2
            RETURNING object_key
            "#,
        )
        .bind(self.config.universe_id)
        .bind(digest)
        .bind(now_ms)
        .fetch_optional(connection)
        .await
        .map_err(|error| blob_sql_error("touch blob", error))
    }

    /// Catalog timestamps of one blob: `(created_at_ms, touched_at_ms)`.
    pub async fn blob_timestamps(
        &self,
        blob_ref: &BlobRef,
    ) -> Result<Option<(u64, u64)>, BlobStoreError> {
        let digest = sha256_hex(blob_ref)?;
        let row = sqlx::query(
            r#"
            SELECT created_at_ms, touched_at_ms
            FROM cas_blobs
            WHERE universe_id = $1 AND digest = $2
            "#,
        )
        .bind(self.config.universe_id)
        .bind(digest)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| blob_sql_error("load blob timestamps", error))?;
        row.map(|row| {
            let created_at_ms: i64 = row
                .try_get("created_at_ms")
                .map_err(|error| blob_sql_error("decode blob created time", error))?;
            let touched_at_ms: i64 = row
                .try_get("touched_at_ms")
                .map_err(|error| blob_sql_error("decode blob touched time", error))?;
            Ok((
                i64_to_u64(created_at_ms, "blob created time")
                    .map_err(|message| BlobStoreError::Store { message })?,
                i64_to_u64(touched_at_ms, "blob touched time")
                    .map_err(|message| BlobStoreError::Store { message })?,
            ))
        })
        .transpose()
    }
}

struct ObjectBlobSource {
    key: String,
    stream: BoxStream<'static, object_store::Result<Bytes>>,
    pending: Bytes,
}

#[async_trait]
impl BlobSource for ObjectBlobSource {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, BlobStoreError> {
        while self.pending.is_empty() {
            let Some(bytes) =
                self.stream.try_next().await.map_err(|e| {
                    crate::shared::object_store_error("read blob stream", &self.key, e)
                })?
            else {
                return Ok(Vec::new());
            };
            self.pending = bytes;
        }
        Ok(self
            .pending
            .split_to(max_bytes.min(self.pending.len()))
            .to_vec())
    }
}

#[async_trait]
impl BlobStore for PgStore {
    async fn put_bytes(&self, bytes: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
        self.put_single_blob(bytes).await
    }

    async fn put_many(&self, blobs: Vec<Vec<u8>>) -> Result<Vec<BlobRef>, BlobStoreError> {
        self.put_blob_batch(blobs).await
    }

    async fn read_many(&self, blob_refs: &[BlobRef]) -> Result<Vec<Vec<u8>>, BlobStoreError> {
        self.read_blob_batch(blob_refs, true).await
    }

    async fn read_many_once(&self, blob_refs: &[BlobRef]) -> Result<Vec<Vec<u8>>, BlobStoreError> {
        self.read_blob_batch(blob_refs, false).await
    }

    async fn retain_blob(&self, blob_ref: &BlobRef) -> Result<(), BlobStoreError> {
        self.touch_blob_refs(std::slice::from_ref(blob_ref)).await
    }

    async fn retain_blobs(&self, blob_refs: &[BlobRef]) -> Result<Vec<u64>, BlobStoreError> {
        self.touch_blob_refs_with_lengths(blob_refs).await
    }

    async fn open_blob_at(
        &self,
        blob_ref: &BlobRef,
        offset: u64,
    ) -> Result<Box<dyn BlobSource + '_>, BlobStoreError> {
        let row: Option<(Option<String>, i64)> = sqlx::query_as(
            "SELECT object_key, byte_len FROM cas_blobs WHERE universe_id=$1 AND digest=$2",
        )
        .bind(self.config.universe_id)
        .bind(sha256_hex(blob_ref)?)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| blob_sql_error("locate blob stream", e))?;
        let (key, length) = row.ok_or_else(|| BlobStoreError::NotFound {
            blob_ref: blob_ref.clone(),
        })?;
        let Some(key) = key else {
            // Legacy deployments may have large inline rows. Slice these in SQL.
            return Ok(harness::storage::blobs::ranged_blob_source(
                self,
                blob_ref.clone(),
                offset,
            ));
        };
        let store = self
            .object_store
            .as_ref()
            .ok_or_else(|| BlobStoreError::Store {
                message: "object store unavailable".into(),
            })?;
        let stream = if offset > 0 && offset >= length as u64 {
            // Object stores refuse a range without bytes.
            stream::empty().boxed()
        } else {
            let options = object_store::GetOptions {
                range: (offset > 0).then_some(object_store::GetRange::Offset(offset)),
                ..Default::default()
            };
            store
                .get_opts(&object_store::path::Path::from(key.as_str()), options)
                .await
                .map_err(|e| crate::shared::object_store_error("open blob stream", &key, e))?
                .into_stream()
        };
        Ok(Box::new(ObjectBlobSource {
            key,
            stream,
            pending: Bytes::new(),
        }))
    }

    async fn read_blob_range(
        &self,
        blob_ref: &BlobRef,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, BlobStoreError> {
        use object_store::ObjectStoreExt;
        if max_bytes > harness::storage::MAX_BLOB_RANGE_BYTES {
            return Err(BlobStoreError::Store {
                message: "blob range limit exceeded".into(),
            });
        }
        // PostgreSQL also slices inline values at the source, even if a deployment
        // uses an unusually high inline threshold. The receiver verifies the whole hash.
        let row = sqlx::query(
            "SELECT byte_len, object_key, CASE WHEN inline_bytes IS NOT NULL \
             THEN substring(inline_bytes FROM (LEAST($3,byte_len)+1)::integer FOR $4) \
             END AS inline_bytes FROM cas_blobs WHERE universe_id=$1 AND digest=$2",
        )
        .bind(self.config.universe_id)
        .bind(sha256_hex(blob_ref)?)
        .bind(i64::try_from(offset).unwrap_or(i64::MAX))
        .bind(max_bytes as i32)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| blob_sql_error("load blob range", e))?
        .ok_or_else(|| BlobStoreError::NotFound {
            blob_ref: blob_ref.clone(),
        })?;
        let length: i64 = row
            .try_get("byte_len")
            .map_err(|e| blob_sql_error("decode blob length", e))?;
        let length = length as u64;
        if offset >= length {
            return Ok(vec![]);
        }
        let end = offset.saturating_add(max_bytes as u64).min(length);
        if let Some(bytes) = row
            .try_get::<Option<Vec<u8>>, _>("inline_bytes")
            .map_err(|e| blob_sql_error("decode inline bytes", e))?
        {
            if bytes.len() as u64 != end - offset {
                return Err(BlobStoreError::Store {
                    message: "inline blob range length mismatch".into(),
                });
            }
            return Ok(bytes);
        }
        let key: String = row
            .try_get("object_key")
            .map_err(|e| blob_sql_error("decode object key", e))?;
        let store = self
            .object_store
            .as_ref()
            .ok_or_else(|| BlobStoreError::Store {
                message: "object store unavailable".into(),
            })?;
        store
            .get_range(&object_store::path::Path::from(key.as_str()), offset..end)
            .await
            .map(|b| b.to_vec())
            .map_err(|e| crate::shared::object_store_error("read object range", &key, e))
    }

    async fn put_stream(
        &self,
        expected: &BlobRef,
        size: u64,
        source: &mut dyn harness::storage::BlobSource,
    ) -> Result<BlobRef, BlobStoreError> {
        self.require_active_universe()
            .await
            .map_err(|error| blob_store_error("admit streamed blob write", error))?;
        // Admission renews existing content without downloading or re-uploading it.
        if self.has_blob(expected).await? {
            if self.stat_blob(expected).await?.byte_len != size {
                return Err(BlobStoreError::Store {
                    message: "existing blob size differs from stream".into(),
                });
            }
            self.retain_blob(expected).await?;
            return Ok(expected.clone());
        }
        if size <= self.config.inline_threshold_bytes.min(8 * 1024 * 1024) as u64 {
            let mut bytes = Vec::new();
            loop {
                let chunk = source.read_chunk(256 * 1024).await?;
                if chunk.is_empty() {
                    break;
                }
                if chunk.len() > 256 * 1024 || bytes.len() as u64 + chunk.len() as u64 > size {
                    return Err(BlobStoreError::Store {
                        message: "blob stream size mismatch".into(),
                    });
                }
                bytes.extend(chunk);
            }
            if bytes.len() as u64 != size || BlobRef::from_bytes(&bytes) != *expected {
                return Err(BlobStoreError::Store {
                    message: "blob stream length/digest mismatch".into(),
                });
            }
            return self.put_single_blob(bytes).await;
        }
        let store = self
            .object_store
            .as_ref()
            .ok_or_else(|| BlobStoreError::Store {
                message: "large blob requires object storage".into(),
            })?;
        // The source can be a slow machine, so nothing of the database is held while
        // it is read. If the universe is deleted meanwhile, the upload is refused
        // below, before there is an object.
        let key = direct_blob_key(&self.config, expected)?;
        let upload = ResumableUpload::begin(
            store.as_ref(),
            self.config.universe_id,
            expected,
            size,
            key,
            source,
        )
        .await?
        .take(expected, source)
        .await?;
        let key = upload.key.clone();
        self.make_object(expected, size as i64, key, upload.complete())
            .await?;
        Ok(expected.clone())
    }

    async fn read_bytes(&self, blob_ref: &BlobRef) -> Result<Vec<u8>, BlobStoreError> {
        let digest = sha256_hex(blob_ref)?;
        if let Some(cache) = &self.blob_cache
            && let Some(bytes) = cache.get(self.config.universe_id, blob_ref)
        {
            return Ok(bytes.to_vec());
        }
        let row = sqlx::query(
            r#"
            SELECT storage_kind, inline_bytes, object_key
            FROM cas_blobs
            WHERE universe_id = $1 AND digest = $2
            "#,
        )
        .bind(self.config.universe_id)
        .bind(digest)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| blob_sql_error("load blob", error))?;

        let Some(row) = row else {
            return Err(BlobStoreError::NotFound {
                blob_ref: blob_ref.clone(),
            });
        };

        let storage_kind: String = row
            .try_get("storage_kind")
            .map_err(|error| blob_sql_error("decode blob storage kind", error))?;
        let bytes = match storage_kind.as_str() {
            "inline" => row
                .try_get::<Option<Vec<u8>>, _>("inline_bytes")
                .map_err(|error| blob_sql_error("decode inline blob bytes", error))?
                .ok_or_else(|| BlobStoreError::Store {
                    message: format!("inline blob '{blob_ref}' has no inline bytes"),
                })?,
            "object" => {
                let object_key = row
                    .try_get::<Option<String>, _>("object_key")
                    .map_err(|error| blob_sql_error("decode blob object key", error))?
                    .ok_or_else(|| BlobStoreError::Store {
                        message: format!("object blob '{blob_ref}' has no object key"),
                    })?;
                self.get_object(&object_key, blob_ref).await?
            }
            other => {
                return Err(BlobStoreError::Store {
                    message: format!("unsupported blob storage kind '{other}' for {blob_ref}"),
                });
            }
        };

        let actual = BlobRef::from_bytes(&bytes);
        if &actual != blob_ref {
            return Err(BlobStoreError::Store {
                message: format!("blob hash mismatch: expected {blob_ref}, got {actual}"),
            });
        }
        // Only hash-verified bytes enter the cache.
        if let Some(cache) = &self.blob_cache {
            cache.insert(self.config.universe_id, blob_ref, &bytes);
        }
        Ok(bytes)
    }

    async fn has_blob(&self, blob_ref: &BlobRef) -> Result<bool, BlobStoreError> {
        let digest = sha256_hex(blob_ref)?;
        sqlx::query(
            r#"
            SELECT 1
            FROM cas_blobs
            WHERE universe_id = $1 AND digest = $2
            "#,
        )
        .bind(self.config.universe_id)
        .bind(digest)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.is_some())
        .map_err(|error| blob_sql_error("check blob existence", error))
    }

    async fn stat_blob(&self, blob_ref: &BlobRef) -> Result<BlobInfo, BlobStoreError> {
        let digest = sha256_hex(blob_ref)?;
        let row = sqlx::query(
            r#"
            SELECT byte_len
            FROM cas_blobs
            WHERE universe_id = $1 AND digest = $2
            "#,
        )
        .bind(self.config.universe_id)
        .bind(digest)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| blob_sql_error("stat blob", error))?;

        let Some(row) = row else {
            return Err(BlobStoreError::NotFound {
                blob_ref: blob_ref.clone(),
            });
        };
        let byte_len = row
            .try_get::<i64, _>("byte_len")
            .map_err(|error| blob_sql_error("decode blob byte length", error))?;
        Ok(BlobInfo {
            blob_ref: blob_ref.clone(),
            byte_len: i64_to_u64(byte_len, "blob byte length")
                .map_err(|message| BlobStoreError::Store { message })?,
        })
    }

    /// A range of the primary key: as much work as the lookup of one hash.
    async fn blobs_starting_with(&self, start: &RefStart) -> Result<Vec<BlobRef>, BlobStoreError> {
        let found: Vec<String> = sqlx::query_scalar(
            "SELECT blob_ref FROM cas_blobs
             WHERE universe_id = $1 AND digest BETWEEN $2 AND $3
             ORDER BY digest LIMIT 2",
        )
        .bind(self.config.universe_id)
        .bind(format!("{:0<64}", start.as_str()))
        .bind(format!("{:f<64}", start.as_str()))
        .fetch_all(&self.pool)
        .await
        .map_err(|error| blob_sql_error("find blobs by the start of their hash", error))?;
        found
            .into_iter()
            .map(|blob_ref| {
                BlobRef::parse(blob_ref).map_err(|error| BlobStoreError::Store {
                    message: error.to_string(),
                })
            })
            .collect()
    }
}

#[async_trait]
impl BlobGraphStore for PgStore {
    async fn record_blob_edges(&self, edges: Vec<BlobEdge>) -> Result<(), BlobStoreError> {
        if edges.is_empty() {
            return Ok(());
        }
        let mut parents = Vec::with_capacity(edges.len());
        let mut children = Vec::with_capacity(edges.len());
        let mut kinds = Vec::with_capacity(edges.len());
        for edge in edges {
            if edge.edge_kind.is_empty() {
                return Err(BlobStoreError::Store {
                    message: "blob edge kind must not be empty".into(),
                });
            }
            parents.push(sha256_hex(&edge.parent)?.to_owned());
            children.push(sha256_hex(&edge.child)?.to_owned());
            kinds.push(edge.edge_kind);
        }
        // A snapshot of a large folder has one edge per file, so all edges
        // go in one statement instead of one round trip each.
        sqlx::query(
            r#"
            INSERT INTO cas_blob_edges (
                universe_id,
                parent_digest,
                child_digest,
                edge_kind
            )
            SELECT $1, edge.parent_digest, edge.child_digest, edge.edge_kind
            FROM unnest($2::text[], $3::text[], $4::text[])
                AS edge (parent_digest, child_digest, edge_kind)
            ORDER BY edge.parent_digest, edge.child_digest
            ON CONFLICT (universe_id, parent_digest, child_digest, edge_kind) DO NOTHING
            "#,
        )
        .bind(self.config.universe_id)
        .bind(parents)
        .bind(children)
        .bind(kinds)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|error| blob_sql_error("record blob edges", error))
    }

    async fn parents_with_edges(
        &self,
        parents: &[BlobRef],
        edge_kind: &str,
    ) -> Result<BTreeSet<BlobRef>, BlobStoreError> {
        let digests = parents
            .iter()
            .map(sha256_hex)
            .collect::<Result<Vec<_>, _>>()?;
        let found: Vec<String> = sqlx::query_scalar(
            "SELECT parent.digest FROM unnest($2::text[]) AS parent (digest)
             WHERE EXISTS (
                 SELECT 1 FROM cas_blob_edges AS edge
                 WHERE edge.universe_id = $1 AND edge.parent_digest = parent.digest
                   AND edge.edge_kind = $3
             )",
        )
        .bind(self.config.universe_id)
        .bind(digests)
        .bind(edge_kind)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| blob_sql_error("look for blob edges", error))?;
        let found: BTreeSet<String> = found.into_iter().collect();
        Ok(parents
            .iter()
            .filter(|parent| sha256_hex(parent).is_ok_and(|digest| found.contains(digest)))
            .cloned()
            .collect())
    }
}
