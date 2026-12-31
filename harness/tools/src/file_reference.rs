//! `file_reference`: stores one file as it is now and names it.

use crate::{
    builtin::BuiltinToolContext,
    content::StoredContent,
    error::ToolResult,
    fs::tools::{invalid_request, resolve_path},
    runtime::{ToolInvocationOutput, decode_args, encode_output},
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReferenceArgs {
    path: crate::fs::FsPath,
}

/// Stores the file, unless its content is stored already. The content never gets into the
/// answer.
pub(crate) async fn invoke_reference(
    ctx: BuiltinToolContext<'_>,
    arguments: serde_json::Value,
) -> ToolResult<ToolInvocationOutput> {
    let args: ReferenceArgs = decode_args(arguments)?;
    let ctx = ctx.filesystem()?;
    let path = resolve_path(ctx, &args.path)?;
    let file = ctx.fs.store_file(&path).await?;
    // Stays stored until the result keeps it.
    let lengths = ctx
        .blobs
        .retain_blobs(std::slice::from_ref(&file.blob_ref))
        .await?;
    if lengths != [file.size_bytes] {
        return Err(invalid_request(
            "the size of the file differs from its stored content",
        ));
    }
    let content = StoredContent {
        blob_ref: file.blob_ref,
        byte_len: file.size_bytes,
        name: path.as_str().rsplit('/').next().map(str::to_owned),
        media_type: file.media_type,
    };
    let reference = content.reference();
    let visible = format!(
        "Reference: {reference}\nUse [label]({reference}) to link this version of the file, or ![description]({reference}) to display it inline if it is an image."
    );
    Ok(encode_output(&content.descriptor(), visible)?.keeping([content.blob_ref]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::{
        BlobRef,
        storage::{BlobStore, InMemoryBlobStore},
    };
    use std::sync::Arc;

    struct MetadataOnlyStore {
        inner: Arc<InMemoryBlobStore>,
        file: BlobRef,
    }

    #[async_trait::async_trait]
    impl BlobStore for MetadataOnlyStore {
        async fn put_bytes(
            &self,
            bytes: Vec<u8>,
        ) -> Result<BlobRef, harness::storage::BlobStoreError> {
            self.inner.put_bytes(bytes).await
        }
        async fn read_bytes(
            &self,
            reference: &BlobRef,
        ) -> Result<Vec<u8>, harness::storage::BlobStoreError> {
            assert_ne!(
                reference, &self.file,
                "reference creation must not read file contents"
            );
            self.inner.read_bytes(reference).await
        }
        async fn has_blob(
            &self,
            reference: &BlobRef,
        ) -> Result<bool, harness::storage::BlobStoreError> {
            self.inner.has_blob(reference).await
        }
        async fn stat_blob(
            &self,
            reference: &BlobRef,
        ) -> Result<harness::storage::BlobInfo, harness::storage::BlobStoreError> {
            self.inner.stat_blob(reference).await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_file_is_named_without_reading_its_bytes() {
        let store = Arc::new(InMemoryBlobStore::new());
        let content = store.put_bytes(b"report".to_vec()).await.unwrap();
        let snapshot = vfs::create_inline_snapshot(
            store.as_ref(),
            None,
            vfs::CreateInlineSnapshotRequest::new(vec![
                vfs::InlineFile::new("/my report.md", b"report".to_vec())
                    .unwrap()
                    .with_media_type("text/markdown"),
            ]),
        )
        .await
        .unwrap()
        .snapshot_ref;
        let store = Arc::new(MetadataOnlyStore {
            inner: store,
            file: content.clone(),
        });
        let fs = crate::fs::VfsSnapshotFileSystem::new(store.clone(), snapshot);
        let ctx = crate::fs::FsToolContext::new(Arc::new(fs), store);
        let ctx = BuiltinToolContext::Vfs(&ctx);
        let result = invoke_reference(ctx, serde_json::json!({"path":"/my report.md"}))
            .await
            .unwrap();
        let reference = format!(
            "{}/my-report.md",
            harness::content_refs::RefStart::of(&content)
        );
        assert_eq!(
            result.output_json,
            serde_json::json!({"ref":reference,"byte_len":6,"media_type":"text/markdown"})
        );
        assert!(
            result
                .model_visible_text
                .contains(&format!("]({reference})"))
        );
        assert_eq!(result.refs, vec![content]);
        assert!(result.media.is_empty() && result.effects.is_empty());
        assert!(
            invoke_reference(ctx, serde_json::json!({"path":"/"}))
                .await
                .is_err()
        );
    }
}
