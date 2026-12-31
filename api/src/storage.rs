use super::*;

/// `blobs/put` is batch-native: pass one item to store a single blob. Results
/// come back in request order. Uploads are eligible for collection after the
/// deployment's grace period unless retained by a durable resource. Reads do
/// not extend retention; admitting an existing ref refreshes its grace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobPutParams {
    #[serde(default)]
    pub blobs: Vec<BlobPutItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobPutItem {
    pub bytes_base64: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobPutResult {
    pub blob_ref: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobPutResponse {
    #[serde(default)]
    pub blobs: Vec<BlobPutResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobReadParams {
    /// The blob's hash as `sha256:` with 64 hex characters, or the reference that agents
    /// write in their answers, such as `ref:3f9a2c1d4e7b5a60/report.pdf`. Of a reference,
    /// only the 16 characters count.
    pub blob_ref: String,
}

/// Most parts one `blobs/compose` may join. At the CLI's 256 MiB parts this
/// covers more than the one TiB a store accepts for one blob.
pub const MAX_BLOB_COMPOSE_PARTS: usize = 10_000;

/// Join already uploaded blobs, in order, into the blob `blobRef`. A client
/// uploads a large file as parts through `blobs/upload`, asks `blobs/has`
/// which parts already exist to resume, then composes them. The Runtime checks
/// the joined length and SHA-256 against `blobRef` before publishing it.
/// Parts stay ordinary blobs and are collected after the usual grace period.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BlobComposeParams {
    /// The ref of the joined content.
    pub blob_ref: String,
    /// Refs of the parts in order, at least one and at most 10,000. A part may
    /// repeat.
    pub parts: Vec<String>,
    /// Length of the joined content: the sum of the parts' lengths.
    pub size_bytes: u64,
}

/// Immutable content and its encoding. A reference can name plain text,
/// provider-native JSON, or media; it does not imply a UTF-8 text payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContentRefView {
    pub blob_ref: String,
    pub mime: Option<String>,
    pub provider_kind: Option<String>,
    /// What the model calls an image or a PDF that it was shown: `ref:` plus the first 16
    /// hex characters of `blobRef`. The model writes it as a URL
    /// (`![…](ref:3f9a2c1d4e7b5a60/photo.png)`), and `blobs/read` takes it too.
    /// Absent for text and other content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_ref: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobHasParams {
    #[serde(default)]
    pub blob_refs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobHasItem {
    pub blob_ref: String,
    pub exists: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobHasResponse {
    #[serde(default)]
    pub blobs: Vec<BlobHasItem>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsSnapshotCommitParams {
    pub manifest: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsSnapshotCommitResponse {
    pub snapshot_ref: String,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsSnapshotReadParams {
    pub snapshot_ref: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsSnapshotReadResponse {
    pub snapshot_ref: String,
    pub manifest: Value,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Snapshot to seed the workspace from. Absent starts the workspace from
    /// the empty snapshot, committed server-side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceCreateResponse {
    pub workspace: VfsWorkspaceView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceReadParams {
    pub workspace_id: String,
}

/// Read a file from a workspace's current head, by path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VfsWorkspaceFileReadParams {
    pub workspace_id: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceReadResponse {
    pub workspace: VfsWorkspaceView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceUpdateParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    pub snapshot_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceUpdateResponse {
    pub workspace: VfsWorkspaceView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VfsWorkspaceFilesUpdateParams {
    pub workspace_id: String,
    /// Applied in this order, each to the result of those before it.
    pub changes: Vec<VfsWorkspaceFileChange>,
    /// Fail if the workspace has another revision, whichever files changed. Usually
    /// `expected` of each change is what you want.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

/// One change of a workspace's files. Every path is absolute.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum VfsWorkspaceFileChange {
    /// Write a file. Missing directories above it are created. A directory at the
    /// path, or a file above it, is a conflict.
    Put {
        path: String,
        /// The content, which has to be uploaded already.
        blob_ref: String,
        /// Absent keeps what the file at the path has. A new file is not executable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        executable: Option<bool>,
        /// Absent keeps what the file at the path has.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
        /// What has to be at the path. Absent replaces any file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<VfsWorkspaceEntryState>,
    },
    /// Create a directory and those above it. One that exists stays as it is.
    CreateDirectory { path: String },
    /// Remove a file, or a directory with everything in it. Without `expected`, a path
    /// that holds nothing is fine.
    Remove {
        path: String,
        /// What has to be at the path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<VfsWorkspaceEntryState>,
    },
    /// Move a file, or a directory with everything in it. Something at the new path is
    /// a conflict, and so is nothing at the old one.
    Move {
        path: String,
        new_path: String,
        /// What has to be at the old path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<VfsWorkspaceEntryState>,
    },
}

/// What a path of a workspace holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum VfsWorkspaceEntryState {
    /// A file with this content.
    File {
        blob_ref: String,
    },
    /// A directory, whatever is in it.
    Directory,
    Nothing,
}

/// A path that holds something else than a change expects.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceFileConflict {
    pub path: String,
    /// What is there now.
    pub found: VfsWorkspaceEntryState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceFilesUpdateResponse {
    /// The workspace afterwards. It has the old revision if nothing changed.
    pub workspace: VfsWorkspaceView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceDeleteParams {
    pub workspace_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceDeleteResponse {
    pub workspace: VfsWorkspaceView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceView {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_snapshot_ref: Option<String>,
    pub head_snapshot_ref: String,
    /// File count of the head snapshot.
    pub files: u64,
    /// Total byte size of the head snapshot.
    pub bytes: u64,
    pub revision: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceListParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceListResponse {
    #[serde(default)]
    pub workspaces: Vec<VfsWorkspaceView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceRevisionListParams {
    pub workspace_id: String,
    /// Only revisions older than this one. Pass nextBefore of the previous page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// At most this many revisions, 50 unless given and never more than 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceRevisionListResponse {
    /// Newest first.
    #[serde(default)]
    pub revisions: Vec<VfsWorkspaceRevisionView>,
    /// Present when there are older revisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<u64>,
}

/// One state that a workspace had.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceRevisionView {
    pub revision: u64,
    pub snapshot_ref: String,
    /// File count of the state.
    pub files: u64,
    /// Total byte size of the state.
    pub bytes: u64,
    pub created_at_ms: i64,
    pub kind: VfsWorkspaceRevisionKind,
    pub author: VfsWorkspaceRevisionAuthor,
    /// The revision that a restore brought back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<u64>,
}

/// Why a revision exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum VfsWorkspaceRevisionKind {
    /// Somebody changed the workspace.
    Change,
    /// A version that was changed at the same time as the workspace and lost. It
    /// is kept to be looked at or restored; the next revision has the result.
    KeptVersion,
    /// An earlier revision was restored.
    Restore,
}

/// Who made a revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum VfsWorkspaceRevisionAuthor {
    /// The actor that the caller named for its request.
    Principal { id: String },
    /// An agent, with its file tools.
    Session { id: String },
    /// Something on a machine that the workspace is connected to.
    Environment { id: String },
    /// The runtime, or a caller that named nobody.
    System,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceRevisionRestoreParams {
    pub workspace_id: String,
    /// The revision whose state becomes the newest one.
    pub revision: u64,
    /// The current revision of the workspace, to fail if somebody changed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceRevisionRestoreResponse {
    pub workspace: VfsWorkspaceView,
}
