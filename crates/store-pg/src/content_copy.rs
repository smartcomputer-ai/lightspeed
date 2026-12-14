//! Deployment-only transfers between stores on the same database and object store.
//! Stage immutable bytes with upload grace, then publish the graph in one transaction.
//! No target row points into the source universe's object namespace.

use std::collections::{BTreeMap, BTreeSet};

use futures_util::{StreamExt, TryStreamExt, stream};
use harness::{
    BlobRef,
    storage::{BlobEdge, BlobStore, BlobStoreError},
};
use object_store::{ObjectStoreExt, path::Path};
use vfs::{VfsSnapshotSource, VfsSnapshotStore};

use crate::{
    PgStore,
    object::direct_blob_key,
    shared::{blob_sql_error, blob_store_error, object_store_error, sha256_hex, unix_now_ms},
};

type Result<T> = std::result::Result<T, BlobStoreError>;

fn invalid(message: impl Into<String>) -> BlobStoreError {
    BlobStoreError::Store {
        message: message.into(),
    }
}

fn sql(error: sqlx::Error) -> BlobStoreError {
    blob_sql_error("copy content", error)
}

fn reference(digest: String) -> Result<BlobRef> {
    BlobRef::parse(format!("sha256:{digest}")).map_err(|e| invalid(e.to_string()))
}

/// Return the count and logical size of distinct reachable blobs. UNION visits
/// shared descendants once and terminates even if a writer recorded a cycle.
pub async fn copy_blob_graph(
    source: &PgStore,
    target: &PgStore,
    roots: &[BlobRef],
) -> Result<(u64, u64)> {
    let digests = roots.iter().map(sha256_hex).collect::<Result<Vec<_>>>()?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "WITH RECURSIVE reachable(digest) AS (
            SELECT unnest($2::text[])
            UNION
            SELECT e.child_digest FROM cas_blob_edges e
            JOIN reachable r ON r.digest = e.parent_digest WHERE e.universe_id = $1
         )
         SELECT parent_digest, child_digest, edge_kind FROM cas_blob_edges
         JOIN reachable ON digest = parent_digest WHERE universe_id = $1",
    )
    .bind(source.config.universe_id)
    .bind(digests)
    .fetch_all(&source.pool)
    .await
    .map_err(sql)?;
    let mut refs: BTreeSet<_> = roots.iter().cloned().collect();
    let mut edges = Vec::with_capacity(rows.len());
    for (parent, child, kind) in rows {
        let child = reference(child)?;
        refs.insert(child.clone());
        edges.push(BlobEdge::new(reference(parent)?, child, kind));
    }
    let bytes = transfer(source, target, refs.iter(), edges, None).await?;
    Ok((refs.len() as u64, bytes))
}

/// A file is opaque even if its digest also serves as a graph root elsewhere.
/// Derive direct edges from the committed manifest, never from arbitrary JSON.
pub async fn copy_vfs_snapshot(
    source: &PgStore,
    target: &PgStore,
    root: &BlobRef,
) -> Result<vfs::VfsTotals> {
    source
        .read_snapshot(root)
        .await
        .map_err(|error| match error {
            vfs::VfsCatalogError::NotFound { .. } => BlobStoreError::NotFound {
                blob_ref: root.clone(),
            },
            other => invalid(other.to_string()),
        })?;
    let manifest = vfs::read_snapshot_manifest(source, root)
        .await
        .map_err(|e| invalid(e.to_string()))?;
    let files = vfs::manifest_blob_sizes(&manifest).map_err(|e| invalid(e.to_string()))?;
    let edges = files
        .keys()
        .map(|child| BlobEdge::contains(root.clone(), child.clone()))
        .collect();
    transfer(
        source,
        target,
        files.keys().chain([root]),
        edges,
        Some((root, &files)),
    )
    .await?;
    Ok(manifest.totals)
}

async fn transfer<'a>(
    source: &PgStore,
    target: &PgStore,
    refs: impl Iterator<Item = &'a BlobRef>,
    edges: Vec<BlobEdge>,
    snapshot: Option<(&BlobRef, &BTreeMap<BlobRef, u64>)>,
) -> Result<u64> {
    let from = source.config.universe_id;
    let to = target.config.universe_id;
    source
        .require_active_universe()
        .await
        .map_err(|e| blob_store_error("copy source", e))?;
    target
        .require_active_universe()
        .await
        .map_err(|e| blob_store_error("copy target", e))?;
    let digests = refs.map(sha256_hex).collect::<Result<Vec<_>>>()?;
    // Check the source even when the target already has every digest.
    let rows: Vec<(String, Option<i64>, Option<String>, bool)> = sqlx::query_as(
        "SELECT d.digest, s.byte_len, s.object_key, t.digest IS NULL
         FROM unnest($3::text[]) d(digest)
         LEFT JOIN cas_blobs s ON s.universe_id=$1 AND s.digest=d.digest
         LEFT JOIN cas_blobs t ON t.universe_id=$2 AND t.digest=d.digest",
    )
    .bind(from)
    .bind(to)
    .bind(&digests)
    .fetch_all(&source.pool)
    .await
    .map_err(sql)?;
    let mut bytes = 0u64;
    let mut inline = Vec::new();
    let mut objects = Vec::new();
    for (digest, size, key, missing) in rows {
        let blob_ref = reference(digest)?;
        let size = size.ok_or_else(|| BlobStoreError::NotFound {
            blob_ref: blob_ref.clone(),
        })? as u64;
        if let Some((_, files)) = snapshot
            && files
                .get(&blob_ref)
                .is_some_and(|expected| *expected != size)
        {
            return Err(invalid(format!("wrong size for snapshot file {blob_ref}")));
        }
        bytes = bytes
            .checked_add(size)
            .ok_or_else(|| invalid("copy size overflow"))?;
        if missing {
            match key {
                Some(key) => objects.push((blob_ref, size, key)),
                None => inline.push(blob_ref),
            }
        }
    }

    // One SQL transfer for small files. Leave completed uploads in place on
    // interruption so the next attempt only moves outstanding objects.
    if !inline.is_empty() {
        sqlx::query(
            "INSERT INTO cas_blobs (universe_id,digest,byte_len,storage_kind,inline_bytes,created_at_ms,touched_at_ms)
             SELECT $2,digest,byte_len,'inline',inline_bytes,$4,$4 FROM cas_blobs
             WHERE universe_id=$1 AND digest=ANY($3::text[]) AND storage_kind='inline'
             ORDER BY digest ON CONFLICT DO NOTHING",
        )
        .bind(from)
        .bind(to)
        .bind(inline.iter().map(sha256_hex).collect::<Result<Vec<_>>>()?)
        .bind(unix_now_ms())
        .execute(&target.pool)
        .await
        .map_err(sql)?;
    }
    stream::iter(objects)
        .map(
            |(blob, size, key)| async move { copy_object(source, target, &blob, size, &key).await },
        )
        .buffer_unordered(4)
        .try_collect::<Vec<_>>()
        .await?;

    // Renew grace for existing rows too. A concurrent sweep can remove a
    // staged row, in which case fail before publishing any edges or root.
    let mut tx = target
        .object_write_guard()
        .await
        .map_err(|e| blob_store_error("publish copy", e))?;
    let now = unix_now_ms();
    let touched = sqlx::query(
        "UPDATE cas_blobs SET touched_at_ms=GREATEST(touched_at_ms,$3)
         WHERE universe_id=$1 AND digest=ANY($2::text[])",
    )
    .bind(to)
    .bind(&digests)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(sql)?;
    if touched.rows_affected() != digests.len() as u64 {
        return Err(invalid("blob disappeared during copy, retry"));
    }
    if !edges.is_empty() {
        sqlx::query(
            "INSERT INTO cas_blob_edges (universe_id,parent_digest,child_digest,edge_kind)
             SELECT $1,* FROM unnest($2::text[],$3::text[],$4::text[]) ON CONFLICT DO NOTHING",
        )
        .bind(to)
        .bind(
            edges
                .iter()
                .map(|e| sha256_hex(&e.parent))
                .collect::<Result<Vec<_>>>()?,
        )
        .bind(
            edges
                .iter()
                .map(|e| sha256_hex(&e.child))
                .collect::<Result<Vec<_>>>()?,
        )
        .bind(edges.iter().map(|e| &e.edge_kind).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await
        .map_err(sql)?;
    }
    if let Some((root, _)) = snapshot {
        sqlx::query(
            "INSERT INTO vfs_snapshots (universe_id,digest,source_json,created_at_ms)
             VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        )
        .bind(to)
        .bind(sha256_hex(root)?)
        .bind(sqlx::types::Json(VfsSnapshotSource::new("deployment_copy")))
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(sql)?;
    }
    tx.commit().await.map_err(sql)?;
    Ok(bytes)
}

async fn copy_object(
    source: &PgStore,
    target: &PgStore,
    blob: &BlobRef,
    size: u64,
    key: &str,
) -> Result<()> {
    let store = target
        .object_store
        .as_ref()
        .ok_or_else(|| invalid("object storage unavailable"))?;
    let guard = target
        .object_write_guard()
        .await
        .map_err(|e| blob_store_error("copy object", e))?;
    let destination = direct_blob_key(&target.config, blob)?;
    let path = Path::from(destination.as_str());
    if let Err(error) = store.copy(&Path::from(key), &path).await {
        // S3 limits single-request copies to 5 GB. Reuse the bounded,
        // digest-checked multipart upload if native copy is unavailable.
        if size <= 5_000_000_000
            && !matches!(
                error,
                object_store::Error::NotSupported { .. }
                    | object_store::Error::NotImplemented { .. }
            )
        {
            return Err(object_store_error("copy object", key, error));
        }
        guard.rollback().await.map_err(sql)?;
        let mut reader = source.open_blob(blob).await?;
        target.put_stream(blob, size, reader.as_mut()).await?;
        return Ok(());
    }

    // Azure Copy Blob may acknowledge a pending copy. Our CAS stores block
    // blobs, which have length zero until the service commits the blocks.
    let mut delay = std::time::Duration::from_millis(100);
    for _ in 0..60 {
        let meta = store
            .head(&path)
            .await
            .map_err(|e| object_store_error("check copy", &destination, e))?;
        if meta.size == size {
            return target
                .publish_object(
                    guard,
                    blob,
                    size as i64,
                    destination,
                    object_store::PutResult {
                        e_tag: meta.e_tag,
                        version: meta.version,
                        extensions: Default::default(),
                    },
                )
                .await;
        }
        if meta.size != 0 {
            break;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(std::time::Duration::from_secs(2));
    }
    let _ = store.delete(&path).await;
    Err(invalid("incomplete object copy"))
}
