//! Stored content as agents name it, and how a tool finds it.
//!
//! An agent passes a [reference](harness::content_refs) or the result of another tool that
//! has one. The store finds the content by the start of its hash, in every session of the
//! universe. A full hash works as well.

use harness::{
    BlobRef,
    content_refs::{WrittenRef, media_type_of_name, written_ref},
    storage::BlobStore,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{ToolError, ToolResult};

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ContentError {
    #[error(
        "invalid reference: {reference}. Expected ref: with 16 characters, as another tool returned it"
    )]
    InvalidReference { reference: String },
    #[error("nothing is stored under {reference}. Copy references unchanged")]
    UnknownReference { reference: String },
    #[error("{reference} fits more than one stored content, so it can't be used")]
    AmbiguousReference { reference: String },
    #[error("content offset {offset} exceeds blob size {byte_len}")]
    InvalidOffset { offset: u64, byte_len: u64 },
    #[error("{operation} requires {actual_bytes} bytes, exceeding the {max_bytes} byte limit")]
    LimitExceeded {
        operation: String,
        actual_bytes: u64,
        max_bytes: u64,
    },
    #[error(
        "content range at byte offset {offset} is not valid UTF-8 (valid prefix: {valid_up_to} bytes); adjust the byte range or read format bytes"
    )]
    InvalidUtf8 { offset: u64, valid_up_to: usize },
    #[error("content is not a complete JSON value: {message}")]
    InvalidJson { message: String },
    #[error("content cannot be presented as native media: {message}")]
    InvalidMedia { message: String },
}

/// Stored content, and what is known about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredContent {
    pub blob_ref: BlobRef,
    pub byte_len: u64,
    pub name: Option<String>,
    pub media_type: Option<String>,
}

impl StoredContent {
    /// How an agent names it.
    pub fn reference(&self) -> String {
        written_ref(
            &self.blob_ref,
            self.name.as_deref(),
            self.media_type.as_deref(),
        )
    }

    pub fn descriptor(&self) -> ContentDescriptor {
        ContentDescriptor {
            reference: self.reference(),
            byte_len: self.byte_len,
            media_type: self.media_type.clone(),
        }
    }
}

/// Stored content in the result of a tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ContentDescriptor {
    /// Names the content in every tool and session, and in links.
    #[serde(rename = "ref")]
    pub reference: String,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

/// A reference, or any result that has one. Its other fields don't matter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ContentReference {
    Reference(String),
    Described(DescribedReference),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DescribedReference {
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(
        default,
        alias = "mediaType",
        alias = "mimeType",
        skip_serializing_if = "Option::is_none"
    )]
    pub media_type: Option<String>,
    /// Counts more than the label of the reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl From<BlobRef> for ContentReference {
    fn from(value: BlobRef) -> Self {
        Self::Reference(value.to_string())
    }
}

impl ContentReference {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Reference(reference) => reference,
            Self::Described(described) => &described.reference,
        }
    }
}

/// Finds stored content for a tool that is about to use it. That renews its grace, so that
/// it stays until the call's result keeps it.
pub async fn resolve_content(
    blobs: &dyn BlobStore,
    reference: &ContentReference,
) -> ToolResult<StoredContent> {
    let (name, media_type) = match reference {
        ContentReference::Reference(_) => (None, None),
        ContentReference::Described(described) => {
            (described.name.clone(), described.media_type.clone())
        }
    };
    validate_label("name", name.as_deref())?;
    validate_label("media_type", media_type.as_deref())?;
    let (blob_ref, label) = find_content(blobs, reference.as_str()).await?;
    let name = name.or(label);
    let lengths = blobs.retain_blobs(std::slice::from_ref(&blob_ref)).await?;
    Ok(StoredContent {
        byte_len: lengths[0],
        media_type: media_type.or_else(|| {
            name.as_deref()
                .and_then(media_type_of_name)
                .map(str::to_owned)
        }),
        blob_ref,
        name,
    })
}

/// Which content a reference means, and its label. Changes nothing.
pub async fn find_content(
    blobs: &dyn BlobStore,
    reference: &str,
) -> ToolResult<(BlobRef, Option<String>)> {
    let reference = reference.trim();
    if let Ok(blob_ref) = BlobRef::parse(reference) {
        return Ok((blob_ref, None));
    }
    let written = WrittenRef::parse(reference).ok_or_else(|| ContentError::InvalidReference {
        reference: reference.chars().take(200).collect(),
    })?;
    let mut found = blobs.blobs_starting_with(&written.start).await?;
    let reference = written.start.to_string();
    match (found.pop(), found.is_empty()) {
        (None, _) => Err(ContentError::UnknownReference { reference }.into()),
        (Some(_), false) => Err(ContentError::AmbiguousReference { reference }.into()),
        (Some(blob_ref), true) => Ok((blob_ref, written.label)),
    }
}

/// Names and types that a caller gives.
pub(crate) fn validate_label(field: &str, value: Option<&str>) -> ToolResult<()> {
    const MAX_BYTES: usize = 1024;
    match value {
        Some(value) if value.trim().is_empty() || value.len() > MAX_BYTES => {
            Err(ToolError::InvalidRequest {
                message: format!("{field} must be at most {MAX_BYTES} bytes and nonblank"),
            })
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use harness::{
        content_refs::RefStart,
        storage::{BlobInfo, BlobStoreError, InMemoryBlobStore},
    };
    use serde_json::json;

    use super::*;

    fn reference(value: serde_json::Value) -> ContentReference {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_reference_a_full_hash_and_a_result_find_the_same_content() {
        let store = InMemoryBlobStore::new();
        let blob_ref = store.put_bytes(b"a,b".to_vec()).await.unwrap();
        store.put_bytes(b"other".to_vec()).await.unwrap();
        let short = RefStart::of(&blob_ref).to_string();
        for (value, name, media_type) in [
            (json!(blob_ref), None, None),
            (json!(short), None, None),
            (json!(format!(" {short}\n")), None, None),
            (
                json!(format!("{short}/t.csv")),
                Some("t.csv"),
                Some("text/csv"),
            ),
            (
                json!({"ref": format!("{short}/t.csv"), "byte_len": 9000, "width": 1}),
                Some("t.csv"),
                Some("text/csv"),
            ),
            (
                json!({"ref": format!("{short}/t.csv"), "name": "Table 1.md"}),
                Some("Table 1.md"),
                Some("text/markdown"),
            ),
            (
                json!({"type": "resource", "ref": short, "mimeType": "text/x"}),
                None,
                Some("text/x"),
            ),
        ] {
            let found = resolve_content(&store, &reference(value.clone()))
                .await
                .unwrap();
            assert_eq!(found.blob_ref, blob_ref, "{value}");
            assert_eq!(found.byte_len, 3, "{value}");
            assert_eq!(found.name.as_deref(), name, "{value}");
            assert_eq!(found.media_type.as_deref(), media_type, "{value}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wrong_and_unknown_references_say_what_is_wrong() {
        let store = InMemoryBlobStore::new();
        for value in [
            "/tmp/file",
            "https://example.org/a",
            "file:0123456789abcdef01234567",
            "media:0123456789ab",
            "ref:0123",
            "sha256:ABCD",
        ] {
            assert!(
                matches!(
                    resolve_content(&store, &reference(json!(value))).await,
                    Err(ToolError::Content(ContentError::InvalidReference { .. }))
                ),
                "{value}"
            );
        }
        assert!(matches!(
            resolve_content(&store, &reference(json!("ref:0123456789abcdef/a.txt"))).await,
            Err(ToolError::Content(ContentError::UnknownReference { reference }))
                if reference == "ref:0123456789abcdef"
        ));
        assert!(matches!(
            resolve_content(&store, &BlobRef::from_bytes(b"absent").into()).await,
            Err(ToolError::BlobStore(BlobStoreError::NotFound { .. }))
        ));
    }

    /// Two contents whose hashes start the same can't be made here, so the store claims it.
    struct Ambiguous;

    #[async_trait]
    impl BlobStore for Ambiguous {
        async fn put_bytes(&self, _bytes: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
            unreachable!()
        }
        async fn read_bytes(&self, _blob_ref: &BlobRef) -> Result<Vec<u8>, BlobStoreError> {
            unreachable!()
        }
        async fn has_blob(&self, _blob_ref: &BlobRef) -> Result<bool, BlobStoreError> {
            unreachable!()
        }
        async fn stat_blob(&self, _blob_ref: &BlobRef) -> Result<BlobInfo, BlobStoreError> {
            unreachable!()
        }
        async fn blobs_starting_with(
            &self,
            _start: &RefStart,
        ) -> Result<Vec<BlobRef>, BlobStoreError> {
            Ok(vec![BlobRef::from_bytes(b"a"), BlobRef::from_bytes(b"b")])
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_ambiguous_reference_opens_neither_content() {
        assert!(matches!(
            find_content(&Ambiguous, "ref:0123456789abcdef").await,
            Err(ToolError::Content(ContentError::AmbiguousReference { .. }))
        ));
    }
}
