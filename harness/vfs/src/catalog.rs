use async_trait::async_trait;
use harness::{BlobRef, StringIdError, validate_general_string_id};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{fmt, str::FromStr};
use thiserror::Error;

use crate::{manifest::VfsTotals, tree::EditedTree};

macro_rules! vfs_string_id {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                let value = value.into();
                Self::try_new(value)
                    .unwrap_or_else(|error| panic!("invalid {}: {error}", stringify!($name)))
            }

            pub fn try_new(value: impl Into<String>) -> Result<Self, StringIdError> {
                let value = value.into();
                validate_general_string_id(stringify!($name), &value)?;
                Ok(Self(value))
            }

            pub fn parse(value: impl Into<String>) -> Result<Self, StringIdError> {
                Self::try_new(value)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = StringIdError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::try_new(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = StringIdError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::try_new(value)
            }
        }

        impl FromStr for $name {
            type Err = StringIdError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_new(value)
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::try_new(value).map_err(de::Error::custom)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

vfs_string_id!(VfsWorkspaceId);

#[derive(Debug, Error)]
pub enum VfsCatalogError {
    #[error("vfs catalog {kind} already exists: {id}")]
    AlreadyExists { kind: &'static str, id: String },

    #[error("vfs catalog {kind} not found: {id}")]
    NotFound { kind: &'static str, id: String },

    #[error(
        "vfs workspace revision conflict for {workspace_id}: expected {expected_revision}, actual {actual_revision}"
    )]
    RevisionConflict {
        workspace_id: VfsWorkspaceId,
        expected_revision: u64,
        actual_revision: u64,
    },

    /// It has to be disconnected first.
    #[error(
        "workspace {workspace_id} is connected to {}; disconnect it before you delete it",
        environments.join(", ")
    )]
    Connected {
        workspace_id: VfsWorkspaceId,
        /// Their ids.
        environments: Vec<String>,
    },

    #[error("invalid vfs catalog request: {message}")]
    InvalidInput { message: String },

    #[error("vfs catalog store failure: {message}")]
    Store { message: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsSnapshotRecord {
    pub snapshot_ref: BlobRef,
    pub source: VfsSnapshotSource,
    pub display_name: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsSnapshotSource {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_ref: Option<BlobRef>,
}

impl VfsSnapshotSource {
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            subject: None,
            metadata_ref: None,
        }
    }

    pub fn unknown() -> Self {
        Self::new("unknown")
    }

    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    pub fn with_metadata_ref(mut self, metadata_ref: BlobRef) -> Self {
        self.metadata_ref = Some(metadata_ref);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsWorkspaceRecord {
    pub workspace_id: VfsWorkspaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub base_snapshot_ref: Option<BlobRef>,
    pub head_snapshot_ref: BlobRef,
    /// Totals of the head snapshot, so that listings need no blobs.
    pub head_totals: VfsTotals,
    pub revision: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Create a workspace with its first revision, which has the number zero.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateVfsWorkspaceRecord {
    pub workspace_id: VfsWorkspaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub base_snapshot_ref: Option<BlobRef>,
    pub head_snapshot_ref: BlobRef,
    pub head_totals: VfsTotals,
    pub author: RevisionAuthor,
    pub created_at_ms: i64,
}

/// Why a revision exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RevisionKind {
    /// Somebody changed the workspace.
    Change,
    /// A version that lost against the workspace's. It is only kept so that it
    /// can be looked at or restored; the next revision has the result.
    KeptVersion,
    /// An earlier revision became the newest one again.
    Restore,
}

/// Who made a revision, as far as the writer knows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RevisionAuthor {
    Principal { id: String },
    Session { id: String },
    Environment { id: String },
    System,
}

/// One state that a workspace had.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsWorkspaceRevision {
    pub revision: u64,
    pub snapshot_ref: BlobRef,
    pub totals: VfsTotals,
    pub created_at_ms: i64,
    pub kind: RevisionKind,
    pub author: RevisionAuthor,
    /// The revision that a [`RevisionKind::Restore`] brought back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewRevision {
    pub snapshot_ref: BlobRef,
    pub totals: VfsTotals,
    pub kind: RevisionKind,
    pub author: RevisionAuthor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<u64>,
}

impl NewRevision {
    /// An ordinary change with `tree` as its result.
    pub fn change(tree: EditedTree, author: RevisionAuthor) -> Self {
        Self {
            snapshot_ref: tree.snapshot_ref,
            totals: tree.totals,
            kind: RevisionKind::Change,
            author,
            source_revision: None,
        }
    }
}

/// Add revisions to a workspace, all or none. The last one becomes the head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitWorkspace {
    pub workspace_id: VfsWorkspaceId,
    /// The revision that the change was made from. The commit fails with
    /// [`VfsCatalogError::RevisionConflict`] if the workspace has another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    /// When present, replaces the workspace display name alongside the head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// In the order of their numbers, at least one. A change to the state that the
    /// workspace has already adds none, so that a new display name alone keeps the
    /// revision.
    pub revisions: Vec<NewRevision>,
    pub updated_at_ms: i64,
}

impl CommitWorkspace {
    /// For stores: the revisions that say something, if the workspace is at `head`.
    pub fn new_revisions<'a>(&'a self, head: &'a BlobRef) -> Vec<&'a NewRevision> {
        let mut current = head;
        self.revisions
            .iter()
            .filter(|revision| {
                let same =
                    revision.kind == RevisionKind::Change && revision.snapshot_ref == *current;
                current = &revision.snapshot_ref;
                !same
            })
            .collect()
    }

    /// For stores: refuse a commit that makes no sense.
    pub fn validate(&self) -> Result<(), VfsCatalogError> {
        if self.revisions.is_empty() {
            return Err(VfsCatalogError::InvalidInput {
                message: "a workspace commit needs at least one revision".to_owned(),
            });
        }
        for revision in &self.revisions {
            if revision.source_revision.is_some() != (revision.kind == RevisionKind::Restore) {
                return Err(VfsCatalogError::InvalidInput {
                    message: "exactly a restore names its source revision".to_owned(),
                });
            }
        }
        Ok(())
    }
}

#[async_trait]
pub trait VfsSnapshotStore: Send + Sync {
    async fn record_snapshot(&self, record: VfsSnapshotRecord) -> Result<(), VfsCatalogError>;

    async fn read_snapshot(
        &self,
        snapshot_ref: &BlobRef,
    ) -> Result<VfsSnapshotRecord, VfsCatalogError>;
}

#[async_trait]
pub trait VfsWorkspaceStore: Send + Sync {
    async fn create_workspace(
        &self,
        record: CreateVfsWorkspaceRecord,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError>;

    async fn read_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError>;

    /// Enumerate every workspace in the store, most recently updated first.
    async fn list_workspaces(&self) -> Result<Vec<VfsWorkspaceRecord>, VfsCatalogError>;

    /// Returns the workspace as it is afterwards. Its revision is the old one if the
    /// commit adds none.
    async fn commit_workspace(
        &self,
        request: CommitWorkspace,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError>;

    /// Revisions older than `before`, or the newest ones, newest first. Old
    /// revisions are deleted after a while, so the list can end before zero.
    async fn list_revisions(
        &self,
        workspace_id: &VfsWorkspaceId,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<VfsWorkspaceRevision>, VfsCatalogError>;

    async fn read_revision(
        &self,
        workspace_id: &VfsWorkspaceId,
        revision: u64,
    ) -> Result<VfsWorkspaceRevision, VfsCatalogError>;

    async fn delete_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError>;
}

pub trait VfsCatalogStore: VfsSnapshotStore + VfsWorkspaceStore {}

impl<T> VfsCatalogStore for T where T: VfsSnapshotStore + VfsWorkspaceStore {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vfs_workspace_id_uses_harness_string_id_rules() {
        let id = VfsWorkspaceId::new("workspace-1");

        assert_eq!(id.as_str(), "workspace-1");
        assert!(VfsWorkspaceId::try_new("-workspace").is_err());
        assert!(VfsWorkspaceId::try_new("workspace/path").is_err());
        assert!(VfsWorkspaceId::try_new("").is_err());
    }

    #[test]
    fn revision_authors_are_small_tagged_documents() {
        for (author, json) in [
            (
                RevisionAuthor::Principal { id: "p".into() },
                serde_json::json!({"kind": "principal", "id": "p"}),
            ),
            (
                RevisionAuthor::System,
                serde_json::json!({"kind": "system"}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&author).unwrap(), json);
            assert_eq!(
                serde_json::from_value::<RevisionAuthor>(json).unwrap(),
                author
            );
        }
        assert_eq!(
            serde_json::to_value(RevisionKind::KeptVersion).unwrap(),
            "keptVersion"
        );
    }

    #[test]
    fn catalog_records_round_trip_as_json() {
        let snapshot_ref = BlobRef::from_bytes(b"manifest");
        let workspace_id = VfsWorkspaceId::new("workspace-1");

        let snapshot = VfsSnapshotRecord {
            snapshot_ref: snapshot_ref.clone(),
            source: VfsSnapshotSource::new("skill")
                .with_subject("openai-docs")
                .with_metadata_ref(BlobRef::from_bytes(b"skill metadata")),
            display_name: Some("OpenAI Docs".to_string()),
            created_at_ms: 10,
        };
        let encoded = serde_json::to_string(&snapshot).unwrap();
        let decoded: VfsSnapshotRecord = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, snapshot);

        let workspace = VfsWorkspaceRecord {
            workspace_id: workspace_id.clone(),
            display_name: Some("Scratch".to_string()),
            base_snapshot_ref: Some(snapshot_ref.clone()),
            head_snapshot_ref: BlobRef::from_bytes(b"head"),
            head_totals: VfsTotals {
                files: 3,
                bytes: 42,
            },
            revision: 7,
            created_at_ms: 11,
            updated_at_ms: 12,
        };
        let encoded = serde_json::to_string(&workspace).unwrap();
        let decoded: VfsWorkspaceRecord = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, workspace);
    }
}
