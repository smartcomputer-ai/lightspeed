//! Whole files of any size, from a machine into the blob store and back.
//!
//! The hash comes first: a content that the other side has is not sent. Everything else
//! goes in parts, one after the other. If the connection breaks in between, a later
//! attempt goes on where this one stopped, as far as the receiver still has the beginning.

use std::time::Duration;

use async_trait::async_trait;
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    bytes::ByteChunk,
    data::fs::{
        FileKind, FilePart, FileVersion, GetMetadataParams, GetMetadataResponse, ReadFileParams,
        WriteCondition, WriteFileParams,
    },
    manifest::{FsGetMetadata, FsReadFile, FsWriteFile},
    paths::{ContentDigest, EnvironmentPath},
};
use harness::{
    BlobRef,
    storage::{BlobSource, BlobStore, BlobStoreError},
};

use super::remote::{RemoteEnvironmentFileSystem, environment_path, map_fs_error};
use crate::fs::{FsError, FsPath, FsResult};

/// For one part over a slow connection.
pub(super) const PART_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// For the machine to read or copy a whole file, whatever its size.
pub(super) const WHOLE_FILE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How often a file is read again that has changed meanwhile.
const READ_ATTEMPTS: usize = 3;
/// How often the machine may say that it has not more than before.
const MAX_STALLS: usize = 3;

impl RemoteEnvironmentFileSystem {
    /// Makes sure that the blob store has the file as it is now.
    pub(super) async fn store(&self, path: &FsPath) -> FsResult<::vfs::VfsFile> {
        let mut reason = "it is being changed all the time".to_owned();
        for _ in 0..READ_ATTEMPTS {
            let found = self.describe(path, true).await?;
            if found.metadata.kind != FileKind::File {
                return Err(FsError::InvalidInput {
                    message: format!("{path} is not a file"),
                });
            }
            let Some(digest) = found.digest else {
                continue;
            };
            let file = ::vfs::VfsFile {
                blob_ref: blob_of(&digest)?,
                size_bytes: found.metadata.size_bytes,
                media_type: None,
                executable: found.metadata.executable,
            };
            match self
                .blobs
                .retain_blobs(std::slice::from_ref(&file.blob_ref))
                .await
            {
                Ok(lengths) if lengths == [file.size_bytes] => return Ok(file),
                Ok(_) => {
                    return Err(FsError::Failed {
                        message: format!("the stored content of {path} has another size"),
                    });
                }
                Err(BlobStoreError::NotFound { .. }) => {}
                Err(error) => return Err(blob_error(error)),
            }
            let mut source = MachineFile {
                client: &self.client,
                path: environment_path(path)?,
                version: found.metadata.version,
                size: file.size_bytes,
                part_bytes: self.limits.max_read_file_bytes.max(1),
                offset: 0,
                part: Vec::new().into_iter(),
                failure: None,
                changed: false,
            };
            let stored = self
                .blobs
                .put_stream(&file.blob_ref, file.size_bytes, &mut source)
                .await;
            let Err(error) = stored else {
                return Ok(file);
            };
            if let Some(failure) = source.failure {
                return Err(map_fs_error(failure, path));
            }
            // If all of it was read, it may be the file that has another hash by now.
            if !source.changed && source.offset < source.size {
                return Err(blob_error(error));
            }
            if !source.changed {
                reason = error.to_string();
            }
        }
        Err(FsError::Failed {
            message: format!("{path} could not be stored: {reason}"),
        })
    }

    /// Writes a stored content to a file, unless the file has it already.
    pub(super) async fn send(
        &self,
        path: &FsPath,
        content: &BlobRef,
        size_bytes: u64,
    ) -> FsResult<()> {
        let digest = ContentDigest::parse(content.as_str()).map_err(|_| FsError::Failed {
            message: format!("{content} is not the hash of a content"),
        })?;
        if self.has(path, &digest, size_bytes).await? {
            return Ok(());
        }
        let part_bytes = self.limits.max_write_file_bytes.max(1);
        let is_whole = size_bytes <= part_bytes;
        let mut offset = 0;
        let mut stalls = 0;
        loop {
            let length = part_bytes.min(size_bytes - offset);
            let data = self.stored_part(content, offset, length).await?;
            if is_whole && BlobRef::from_bytes(&data) != *content {
                return Err(FsError::Failed {
                    message: format!("the stored content {content} is damaged"),
                });
            }
            let end = offset + length;
            let params = WriteFileParams {
                path: environment_path(path)?,
                data: ByteChunk::from(data),
                part: (!is_whole).then_some(FilePart {
                    digest,
                    size_bytes,
                    offset,
                }),
                create: WriteCondition::Always,
                if_match: None,
                executable: false,
            };
            // With the last part, the machine puts the whole file in place.
            let timeout = if end == size_bytes {
                WHOLE_FILE_TIMEOUT
            } else {
                PART_TIMEOUT
            };
            let answer = self
                .client
                .call_with_timeout::<FsWriteFile>(&params, timeout)
                .await
                .map_err(|error| map_fs_error(error, path))?;
            let Some(received) = answer.received_bytes else {
                return Ok(());
            };
            if received >= size_bytes {
                return Err(FsError::Failed {
                    message: format!("the machine has all of {path} and did not write it"),
                });
            }
            if received <= offset {
                stalls += 1;
                if stalls > MAX_STALLS {
                    return Err(FsError::Failed {
                        message: format!(
                            "the machine keeps only {received} of {size_bytes} bytes of {path}"
                        ),
                    });
                }
            }
            offset = received;
        }
    }

    /// Whether the file has this content. The machine only reads one of the same size.
    async fn has(&self, path: &FsPath, digest: &ContentDigest, size: u64) -> FsResult<bool> {
        for with_digest in [false, true] {
            let found = match self.describe(path, with_digest).await {
                Ok(found) => found,
                Err(error @ FsError::ConnectionLost { .. }) => return Err(error),
                // Whatever else is wrong with the file, writing it says better.
                Err(_) => return Ok(false),
            };
            if found.metadata.kind != FileKind::File || found.metadata.size_bytes != size {
                return Ok(false);
            }
            if with_digest {
                return Ok(found.digest == Some(*digest));
            }
        }
        Ok(false)
    }

    /// Opened for each part: an object store ends an answer that takes some minutes, and a
    /// whole file over a slow line takes longer.
    async fn stored_part(&self, content: &BlobRef, offset: u64, length: u64) -> FsResult<Vec<u8>> {
        let mut data = Vec::with_capacity(length as usize);
        if length == 0 {
            return Ok(data);
        }
        let mut source = self
            .blobs
            .open_blob_at(content, offset)
            .await
            .map_err(blob_error)?;
        // A store hands out what it has, often less than a part.
        while (data.len() as u64) < length {
            let chunk = source
                .read_chunk(length as usize - data.len())
                .await
                .map_err(blob_error)?;
            if chunk.is_empty() {
                return Err(FsError::Failed {
                    message: "the stored content is shorter than its size".to_owned(),
                });
            }
            data.extend(chunk);
        }
        Ok(data)
    }

    async fn describe(&self, path: &FsPath, include_digest: bool) -> FsResult<GetMetadataResponse> {
        let params = GetMetadataParams {
            path: environment_path(path)?,
            follow_symlinks: true,
            include_digest,
        };
        let answer = if include_digest {
            self.client
                .call_with_timeout::<FsGetMetadata>(&params, WHOLE_FILE_TIMEOUT)
                .await
        } else {
            self.client.get_metadata(&params).await
        };
        answer.map_err(|error| map_fs_error(error, path))
    }
}

/// A file on the machine, as it was when its hash was asked for. Remembers why it
/// ended, because the store only knows that it did.
struct MachineFile<'a> {
    client: &'a DataClient,
    path: EnvironmentPath,
    version: FileVersion,
    size: u64,
    part_bytes: u64,
    /// Where the next part begins.
    offset: u64,
    /// What is left of the last one.
    part: std::vec::IntoIter<u8>,
    failure: Option<ClientError>,
    changed: bool,
}

impl MachineFile<'_> {
    async fn read_part(&mut self) -> Result<(), BlobStoreError> {
        let params = ReadFileParams {
            path: self.path.clone(),
            offset: self.offset,
            max_bytes: self.part_bytes.min(self.size - self.offset),
        };
        let read = self
            .client
            .call_with_timeout::<FsReadFile>(&params, PART_TIMEOUT)
            .await;
        let stopped = |message: String| Err(BlobStoreError::Store { message });
        match read {
            Err(error) => {
                let message = error.to_string();
                self.failure = Some(error);
                stopped(message)
            }
            Ok(answer) if answer.version != self.version || answer.data.is_empty() => {
                self.changed = true;
                stopped("the file has changed while it was read".to_owned())
            }
            Ok(answer) => {
                self.offset += answer.data.len() as u64;
                self.part = answer.data.into_inner().into_iter();
                Ok(())
            }
        }
    }
}

#[async_trait]
impl BlobSource for MachineFile<'_> {
    async fn skip(&mut self, bytes: u64) -> Result<bool, BlobStoreError> {
        if self.offset > 0 || bytes > self.size {
            return Ok(false);
        }
        self.offset = bytes;
        Ok(true)
    }

    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, BlobStoreError> {
        if self.part.len() == 0 && self.offset < self.size {
            self.read_part().await?;
        }
        Ok(self.part.by_ref().take(max_bytes).collect())
    }
}

fn blob_of(digest: &ContentDigest) -> FsResult<BlobRef> {
    BlobRef::parse(digest.to_string()).map_err(|error| FsError::Failed {
        message: error.to_string(),
    })
}

fn blob_error(error: BlobStoreError) -> FsError {
    FsError::Failed {
        message: format!("the content store failed: {error}"),
    }
}
