use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{TryStreamExt, stream::BoxStream};
use harness::{
    BlobRef,
    storage::{BlobEdge, BlobGraphStore, BlobInfo, BlobSource, BlobStore, BlobStoreError},
};
use sqlx::Row;

use crate::{
    PgStore,
    object::direct_blob_key,
    shared::{
        blob_sql_error, blob_store_error, i64_to_u64, sha256_hex, unix_now_ms, usize_to_blob_i64,
    },
};

/// `cas_blobs` has two unique indexes over the same identity: the primary key
/// on `digest` and one on the generated `blob_ref`. `ON CONFLICT` naming only
/// one of them lets a concurrent insert of the same content fail on the other,
/// so inserts arbitrate on every unique index with a bare `ON CONFLICT DO
/// NOTHING` and then touch the winner's row. A sweep can delete that row
/// between the two statements, so the pair is retried a few times.
const PUT_RACE_ATTEMPTS: usize = 3;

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
        let touched: Vec<(String, i64)> = sqlx::query_as(
            "UPDATE cas_blobs SET touched_at_ms = GREATEST(touched_at_ms, $3) \
             WHERE universe_id = $1 AND digest = ANY($2::text[]) RETURNING digest, byte_len",
        )
        .bind(self.config.universe_id)
        .bind(&digests)
        .bind(unix_now_ms())
        .fetch_all(&self.pool)
        .await
        .map_err(|error| blob_sql_error("refresh input blob grace", error))?;
        let touched: std::collections::BTreeMap<_, _> = touched.into_iter().collect();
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

        let upload = self
            .object_write_guard()
            .await
            .map_err(|error| blob_store_error("admit object upload", error))?;
        let object_key = direct_blob_key(&self.config, &blob_ref)?;
        let put_result = self.put_object(&object_key, bytes).await?;
        self.publish_object(upload, &blob_ref, byte_len, object_key, put_result)
            .await?;
        Ok(blob_ref)
    }

    /// Publish an upload or native copy under the same deletion guard and
    /// handle concurrent writers through both unique indexes.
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
            // unused upload is ours to remove. A failed cleanup leaks safely.
            let cleanup = self.delete_blob_objects(&[object_key]).await;
            for (key, error) in cleanup.failures {
                tracing::warn!(%key, %error, "could not delete unused CAS upload");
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
        let mut refs = Vec::with_capacity(blobs.len());
        for bytes in blobs {
            refs.push(self.put_single_blob(bytes).await?);
        }
        Ok(refs)
    }

    async fn retain_blob(&self, blob_ref: &BlobRef) -> Result<(), BlobStoreError> {
        self.touch_blob_refs(std::slice::from_ref(blob_ref)).await
    }

    async fn retain_blobs(&self, blob_refs: &[BlobRef]) -> Result<Vec<u64>, BlobStoreError> {
        self.touch_blob_refs_with_lengths(blob_refs).await
    }

    async fn open_blob(
        &self,
        blob_ref: &BlobRef,
    ) -> Result<Box<dyn BlobSource + '_>, BlobStoreError> {
        use object_store::ObjectStoreExt;
        let key: Option<String> = sqlx::query_scalar(
            "SELECT object_key FROM cas_blobs WHERE universe_id=$1 AND digest=$2",
        )
        .bind(self.config.universe_id)
        .bind(sha256_hex(blob_ref)?)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| blob_sql_error("locate blob stream", e))?
        .ok_or_else(|| BlobStoreError::NotFound {
            blob_ref: blob_ref.clone(),
        })?;
        let Some(key) = key else {
            // Legacy deployments may have large inline rows. Slice these in SQL.
            return Ok(harness::storage::blobs::ranged_blob_source(
                self,
                blob_ref.clone(),
            ));
        };
        let store = self
            .object_store
            .as_ref()
            .ok_or_else(|| BlobStoreError::Store {
                message: "object store unavailable".into(),
            })?;
        let object = store
            .get(&object_store::path::Path::from(key.as_str()))
            .await
            .map_err(|e| crate::shared::object_store_error("open blob stream", &key, e))?;
        Ok(Box::new(ObjectBlobSource {
            key,
            stream: object.into_stream(),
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
        if size > 1024_u64.pow(4) {
            return Err(BlobStoreError::Store {
                message: "streamed blob exceeds one TiB limit".into(),
            });
        }
        let upload = self
            .object_write_guard()
            .await
            .map_err(|error| blob_store_error("admit streamed object upload", error))?;
        let key = direct_blob_key(&self.config, expected)?;
        let store = self
            .object_store
            .as_ref()
            .ok_or_else(|| BlobStoreError::Store {
                message: "large blob requires object storage".into(),
            })?;
        let result =
            crate::object::put_streamed_object(store.as_ref(), &key, expected, size, source)
                .await?;
        self.publish_object(upload, expected, size as i64, key, result)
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
}
