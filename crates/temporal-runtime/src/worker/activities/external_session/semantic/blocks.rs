//! Materialize an item from its committed prefix and buffered page suffix.
use super::*;
use harness::storage::{BlobSource, BlobStoreError};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

impl Page<'_> {
    pub(super) fn put_block(&mut self, id: &str, kind: DraftItemKind, size: &mut u64, text: &str) {
        if text.is_empty() {
            return;
        }
        let block = self
            .blocks
            .entry(id.to_owned())
            .or_insert_with(|| DraftBlock {
                item_id: id.into(),
                kind,
                offset: *size,
                text: String::new(),
            });
        block.text.push_str(text);
        *size += text.len() as u64;
    }
    /// Includes this transaction's buffered suffix. Previously committed bytes
    /// remain addressable until the same transaction retires the item.
    pub(super) async fn take_bytes(
        &mut self,
        id: &str,
        size: u64,
    ) -> Result<Vec<u8>, ActivityError> {
        let tail = self.blocks.remove(id);
        let stored_size = tail.as_ref().map_or(size, |b| b.offset);
        let mut data = Vec::new();
        while (data.len() as u64) < stored_size {
            let offset = data.len() as u64;
            let limit = (stored_size - offset).min(1024 * 1024) as usize;
            let block = self.read_block(id, offset, limit).await?;
            data.extend(block);
        }
        if let Some(tail) = tail {
            data.extend(tail.text.into_bytes())
        }
        if stored_size != 0 {
            self.mutations
                .push(DraftMutation::Retire { item_id: id.into() });
        }
        Ok(data)
    }
    async fn read_block(
        &self,
        id: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>, ActivityError> {
        let block = self
            .drafts
            .read_external_draft(
                &self.request.session_id,
                &self.request.instance_id,
                id,
                offset,
                limit,
            )
            .await
            .map_err(session_store_failure)?;
        if block.is_empty() || block.len() > limit {
            return Err(invalid("incomplete external transcript draft"));
        }
        Ok(block)
    }

    pub(super) async fn seal_text_blob(
        &mut self,
        id: &str,
        size: u64,
    ) -> Result<Option<BlobRef>, ActivityError> {
        if size == 0 {
            return Ok(None);
        }
        if size <= 1024 * 1024 {
            let bytes = self.take_bytes(id, size).await?;
            return Ok(Some(self.blob(bytes).await?));
        }
        let block = self.blocks.remove(id);
        let stored = block.as_ref().map_or(size, |b| b.offset);
        let tail = block.map_or_else(Vec::new, |b| b.text.into_bytes());
        // Object publication takes a database connection. Spool the draft
        // first so concurrent uploads never wait on that same pool for input.
        let mut file = tokio::fs::File::from_std(tempfile::tempfile().map_err(activity_error)?);
        let mut hash = Sha256::new();
        let mut offset = 0;
        while offset < stored {
            let limit = (stored - offset).min(1024 * 1024) as usize;
            let bytes = self.read_block(id, offset, limit).await?;
            hash.update(&bytes);
            file.write_all(&bytes).await.map_err(activity_error)?;
            offset += bytes.len() as u64;
        }
        hash.update(&tail);
        file.write_all(&tail).await.map_err(activity_error)?;
        file.rewind().await.map_err(activity_error)?;
        let expected = BlobRef::from_sha256(hash.finalize().into());
        let mut source = FileBytes(file);
        let reference = self
            .blobs
            .put_stream(&expected, size, &mut source)
            .await
            .map_err(activity_error)?;
        if stored != 0 {
            self.mutations.push(DraftMutation::Retire {
                item_id: id.to_owned(),
            });
        }
        Ok(Some(reference))
    }
}

struct FileBytes(tokio::fs::File);

#[async_trait::async_trait]
impl BlobSource for FileBytes {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, BlobStoreError> {
        let mut bytes = vec![0; max_bytes.min(1024 * 1024)];
        let read = self
            .0
            .read(&mut bytes)
            .await
            .map_err(|error| BlobStoreError::Store {
                message: error.to_string(),
            })?;
        bytes.truncate(read);
        Ok(bytes)
    }
}
