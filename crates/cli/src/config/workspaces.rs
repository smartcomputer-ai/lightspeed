//! Workspaces in universe documents and templates.
//!
//! A `workspaces` entry declares a workspace the document owns whole: an
//! apply creates it when it is missing, with the entry's name and files.
//! `contents` says what the files are. For a managed workspace they are its
//! whole content, and an apply replaces the head when it differs from them.
//! For an open workspace, the default, they are seed files written once:
//! an existing open workspace is never touched.
//!
//! On a direct runtime connection the CLI uploads the files straight to the
//! universe and writes the workspace itself. Through Platform, the CLI turns
//! each workspace's files into one snapshot, names it in the stored content
//! by `snapshotRef`, and uploads and commits it before the put: for a
//! universe document into the universe itself, for a template, which the
//! Platform applies later to many universes, into the template store. The
//! reference is computed locally, so a plan reads the files and sends
//! nothing.

use std::{collections::BTreeSet, path::Path};

use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use harness::BlobRef;
use serde_json::{Map, Value, json};
use vfs::{
    VfsDirectory, VfsEntry, VfsFile, VfsPath, VfsSnapshotManifest, create_manifest_directory,
    encode_snapshot_manifest, replace_manifest_entry,
};

use super::{
    document::{WorkspaceDirectoryFile, WorkspaceEntry, WorkspaceFileEntry},
    plan::{Action, Step, Work},
    resources::Target,
};
use crate::{
    api_client::{HttpAgentApi, api_error},
    vfs_transfer::{
        CasVfsApi, SnapshotEntrySource, SnapshotUploadEntry, SnapshotUploadOptions, executable,
        hash_file, scan_linked_directory, upload_file_blobs,
    },
};

/// The longest workspace id the Platform creates.
pub(crate) const MAX_WORKSPACE_ID_CHARACTERS: usize = 80;
/// The longest name a declared workspace is created with.
pub(crate) const MAX_WORKSPACE_NAME_CHARACTERS: usize = 100;
/// The longest path of a file or directory in a workspace entry.
pub(crate) const MAX_PATH_CHARACTERS: usize = 4096;
/// The most files a template holds across its workspaces, those inside
/// directory entries included.
pub(crate) const MAX_TEMPLATE_FILES: usize = 1000;
/// How often an apply reads the head again after another writer moved it.
const HEAD_MOVE_ATTEMPTS: usize = 5;
/// Why inline text cannot hold a NUL: the Platform stores templates as JSON
/// in PostgreSQL, whose strings refuse it, and gives the same refusal.
const TEXT_NUL_RULE: &str =
    "text content holds no NUL character; give such a file as `contentBase64`";

/// What a path is, for messages and the schema.
pub(crate) const PATH_RULE: &str = "a path is relative to the workspace root, without a leading or trailing `/`, an empty segment, `.` or `..`, a backslash or a control character, and at most 4096 characters";
/// What a workspace id is, for messages and the schema.
pub(crate) const WORKSPACE_ID_RULE: &str = "a workspace id is 1 to 80 lowercase letters, digits, `.`, `_` and `-`, starting with a letter or digit";

/// Whether a workspace id is one the Platform creates.
pub(crate) fn valid_workspace_id(id: &str) -> bool {
    let mut characters = id.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && characters.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '.' | '_' | '-')
        })
        && id.len() <= MAX_WORKSPACE_ID_CHARACTERS
}

/// Whether a path is in the form a workspace entry stores it (see
/// [`PATH_RULE`]).
pub(crate) fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.chars().count() <= MAX_PATH_CHARACTERS
        && !path
            .chars()
            .any(|character| character == '\\' || character <= '\u{1f}' || character == '\u{7f}')
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

/// Whether two paths are the same or one lies inside the other: a directory
/// holds everything under it, so such paths collide.
fn paths_overlap(a: &str, b: &str) -> bool {
    a == b || within(a, b) || within(b, a)
}

/// Whether `inner` lies strictly inside `outer`.
fn within(inner: &str, outer: &str) -> bool {
    inner
        .strip_prefix(outer)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Every check of a `workspaces` section that needs no file: ids and names,
/// each workspace once, paths in stored form, exactly one content form per
/// file, valid base64, and no two paths of one workspace overlapping.
pub(crate) fn check_workspaces(workspaces: &[WorkspaceEntry]) -> Result<()> {
    let mut ids = BTreeSet::new();
    for workspace in workspaces {
        let id = &workspace.workspace_id;
        if !valid_workspace_id(id) {
            bail!("workspaces: `{id}` is not a workspace id; {WORKSPACE_ID_RULE}");
        }
        if !ids.insert(id) {
            bail!("workspaces lists {id} twice");
        }
        if let Some(name) = &workspace.display_name
            && !(1..=MAX_WORKSPACE_NAME_CHARACTERS).contains(&name.chars().count())
        {
            bail!(
                "workspaces/{id}: displayName must be 1-{MAX_WORKSPACE_NAME_CHARACTERS} characters"
            );
        }
        let files = workspace.files.as_deref().unwrap_or_default();
        for (index, file) in files.iter().enumerate() {
            check_file(id, file)?;
            if let Some(other) = files[..index]
                .iter()
                .find(|other| paths_overlap(&other.path, &file.path))
            {
                if other.path == file.path {
                    bail!("workspaces/{id}: {} is listed twice", file.path);
                }
                bail!(
                    "workspaces/{id}: {} and {} overlap; a path cannot lie inside another",
                    file.path,
                    other.path
                );
            }
        }
    }
    Ok(())
}

fn check_file(workspace: &str, file: &WorkspaceFileEntry) -> Result<()> {
    let label = format!("workspaces/{workspace}:{}", file.path);
    if !valid_path(&file.path) {
        bail!(
            "workspaces/{workspace}: `{}` is not a valid path; {PATH_RULE}",
            file.path
        );
    }
    let forms = [
        file.content.is_some(),
        file.content_base64.is_some(),
        file.from.is_some(),
        file.directory.is_some(),
    ];
    if forms.into_iter().filter(|set| *set).count() != 1 {
        bail!("{label}: a file sets exactly one of content, contentBase64, from or directory");
    }
    if file.executable.is_some() && file.from.is_some() {
        bail!("{label}: `executable` comes from the mode of what `from` names; leave it out");
    }
    if file.executable.is_some() && file.directory.is_some() {
        bail!("{label}: a directory is not executable; set `executable` on its files");
    }
    if file
        .content
        .as_ref()
        .is_some_and(|text| text.contains('\0'))
    {
        bail!("{label}: {TEXT_NUL_RULE}");
    }
    if let Some(encoded) = &file.content_base64 {
        decode(encoded).with_context(|| label.clone())?;
    }
    if file
        .from
        .as_ref()
        .is_some_and(|from| from.as_os_str().is_empty())
    {
        bail!("{label}: `from` is empty");
    }
    if let Some(directory) = &file.directory {
        check_directory(&label, directory)?;
    }
    Ok(())
}

/// The files of a directory listed inline: paths in stored form, relative to
/// the directory; each listed once; none both a file and a folder.
fn check_directory(label: &str, files: &[WorkspaceDirectoryFile]) -> Result<()> {
    let mut paths = BTreeSet::new();
    for inner in files {
        if !valid_path(&inner.path) {
            bail!("{label}: `{}` is not a valid path; {PATH_RULE}", inner.path);
        }
        if inner.content.is_some() == inner.content_base64.is_some() {
            bail!(
                "{label}/{}: a file sets exactly one of content or contentBase64",
                inner.path
            );
        }
        if inner
            .content
            .as_ref()
            .is_some_and(|text| text.contains('\0'))
        {
            bail!("{label}/{}: {TEXT_NUL_RULE}", inner.path);
        }
        if let Some(encoded) = &inner.content_base64 {
            decode(encoded).with_context(|| format!("{label}/{}", inner.path))?;
        }
        if !paths.insert(inner.path.as_str()) {
            bail!("{label}/{} is listed twice", inner.path);
        }
    }
    for inner in files {
        let mut folder = String::new();
        let segments: Vec<&str> = inner.path.split('/').collect();
        for segment in &segments[..segments.len() - 1] {
            if !folder.is_empty() {
                folder.push('/');
            }
            folder.push_str(segment);
            if paths.contains(folder.as_str()) {
                bail!("{label}/{folder} is both a file and a folder");
            }
        }
    }
    Ok(())
}

fn decode(encoded: &str) -> Result<Vec<u8>> {
    BASE64
        .decode(encoded)
        .map_err(|error| anyhow!("contentBase64 is not standard base64 with padding: {error}"))
}

/// One file of a declared path: its full path in the workspace and where
/// its bytes are.
#[derive(Clone, Debug)]
pub(crate) struct DeclaredFile {
    pub path: String,
    pub source: SnapshotEntrySource,
    pub blob_ref: BlobRef,
    pub size_bytes: u64,
    pub executable: bool,
}

impl DeclaredFile {
    fn inline(path: String, bytes: Vec<u8>, executable: bool) -> Self {
        Self {
            path,
            blob_ref: BlobRef::from_bytes(&bytes),
            size_bytes: bytes.len() as u64,
            source: SnapshotEntrySource::Bytes(bytes),
            executable,
        }
    }

    fn entry(&self) -> VfsFile {
        VfsFile {
            blob_ref: self.blob_ref.clone(),
            size_bytes: self.size_bytes,
            media_type: None,
            executable: self.executable,
        }
    }
}

/// A file or directory of a workspace entry and what it holds: one file, or
/// a directory and every file in it, ordered by path.
#[derive(Clone, Debug)]
pub(crate) struct DeclaredPath {
    pub path: String,
    pub directory: bool,
    pub files: Vec<DeclaredFile>,
}

/// The paths a workspace entry declares, with their files resolved: inline
/// content decoded, and what `from` names read from disk, relative to
/// `directory`.
pub(crate) fn declared_paths(
    workspace: &WorkspaceEntry,
    directory: &Path,
) -> Result<Vec<DeclaredPath>> {
    workspace
        .files
        .iter()
        .flatten()
        .map(|file| {
            declare(file, directory)
                .with_context(|| format!("workspaces/{}:{}", workspace.workspace_id, file.path))
        })
        .collect()
}

fn declare(file: &WorkspaceFileEntry, directory: &Path) -> Result<DeclaredPath> {
    let executable_set = file.executable == Some(true);
    let single = |declared: DeclaredFile| DeclaredPath {
        path: file.path.clone(),
        directory: false,
        files: vec![declared],
    };
    if let Some(content) = &file.content {
        return Ok(single(DeclaredFile::inline(
            file.path.clone(),
            content.as_bytes().to_vec(),
            executable_set,
        )));
    }
    if let Some(encoded) = &file.content_base64 {
        return Ok(single(DeclaredFile::inline(
            file.path.clone(),
            decode(encoded)?,
            executable_set,
        )));
    }
    if let Some(inner) = &file.directory {
        let mut files = inner
            .iter()
            .map(|inner| {
                let bytes = match (&inner.content, &inner.content_base64) {
                    (Some(content), _) => content.as_bytes().to_vec(),
                    (None, Some(encoded)) => decode(encoded)?,
                    (None, None) => bail!("{}: a file has no content", inner.path),
                };
                Ok(DeclaredFile::inline(
                    format!("{}/{}", file.path, inner.path),
                    bytes,
                    inner.executable == Some(true),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        files.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(DeclaredPath {
            path: file.path.clone(),
            directory: true,
            files,
        });
    }
    let from = file.from.as_ref().context("a file has no content")?;
    let source = directory.join(from);
    let metadata =
        std::fs::metadata(&source).with_context(|| format!("read {}", source.display()))?;
    if metadata.is_dir() {
        // A link inside the folder is content: it is read as what it points
        // to, never dropped, since a file left out would be missing from
        // the workspace.
        let plan = scan_linked_directory(&source, SnapshotUploadOptions::default().limits)?;
        let mut files: Vec<DeclaredFile> = plan
            .files
            .into_iter()
            .map(|entry| DeclaredFile {
                path: format!("{}{}", file.path, entry.vfs_path.as_str()),
                source: entry.source,
                blob_ref: entry.blob_ref,
                size_bytes: entry.size_bytes,
                executable: entry.executable,
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(DeclaredPath {
            path: file.path.clone(),
            directory: true,
            files,
        });
    }
    let (blob_ref, size_bytes) = hash_file(&source)?;
    Ok(single(DeclaredFile {
        path: file.path.clone(),
        source: SnapshotEntrySource::HostPath(source),
        blob_ref,
        size_bytes,
        executable: executable(&metadata),
    }))
}

/// How the Platform's runtime routes name the template store in place of a
/// universe. Uploads there need `manageTemplates`.
pub(crate) const TEMPLATE_STORE: &str = "_template-store";

/// A client for the template store, through the Platform that `api`
/// reaches.
pub(crate) fn template_store_api(api: &HttpAgentApi) -> HttpAgentApi {
    let mut connection = api.connection().clone();
    connection.universe = Some(TEMPLATE_STORE.to_owned());
    HttpAgentApi::with_connection(connection)
}

/// A declared workspace's files as one snapshot: the manifest they make, the
/// reference the runtime gives it once committed, and where each file's
/// bytes are, to upload them.
#[derive(Clone, Debug)]
pub(crate) struct WorkspaceSnapshot {
    pub workspace_id: String,
    pub snapshot_ref: String,
    pub manifest: VfsSnapshotManifest,
    pub files: Vec<SnapshotUploadEntry>,
}

/// The reference a manifest's snapshot gets when it is committed: the blob
/// ref of its encoding, computed as the runtime computes it.
pub(crate) fn snapshot_ref(manifest: &VfsSnapshotManifest) -> Result<String> {
    Ok(BlobRef::from_bytes(&encode_snapshot_manifest(manifest)?)
        .as_str()
        .to_owned())
}

/// What uploading declared files takes: each file at its path in the
/// workspace, with where its bytes are.
fn upload_entries(paths: &[DeclaredPath]) -> Result<Vec<SnapshotUploadEntry>> {
    paths
        .iter()
        .flat_map(|path| &path.files)
        .map(|file| {
            Ok(SnapshotUploadEntry {
                vfs_path: VfsPath::parse(format!("/{}", file.path))?,
                source: file.source.clone(),
                blob_ref: file.blob_ref.clone(),
                size_bytes: file.size_bytes,
                media_type: None,
                executable: file.executable,
            })
        })
        .collect()
}

/// A `workspaces` section as the Platform stores it, for a template or a
/// universe document: each workspace's id, name and contents, and its files
/// as the snapshot `snapshotRef` names. A workspace without files has no
/// snapshot. Returns the section and the snapshots to upload before the put.
pub(crate) fn snapshot_workspaces(
    subject: &str,
    workspaces: &[WorkspaceEntry],
    directory: &Path,
) -> Result<(Vec<Value>, Vec<WorkspaceSnapshot>)> {
    let mut stored = Vec::new();
    let mut snapshots = Vec::new();
    for workspace in workspaces {
        let id = &workspace.workspace_id;
        let mut entry = Map::new();
        entry.insert("workspaceId".to_owned(), json!(id));
        if let Some(name) = &workspace.display_name {
            entry.insert("displayName".to_owned(), json!(name));
        }
        if let Some(contents) = workspace.contents {
            entry.insert("contents".to_owned(), serde_json::to_value(contents)?);
        }
        if workspace
            .files
            .as_ref()
            .is_some_and(|files| !files.is_empty())
        {
            let paths = declared_paths(workspace, directory).with_context(|| subject.to_owned())?;
            let manifest = workspace_manifest(&paths)
                .with_context(|| format!("{subject}: workspaces/{id}"))?;
            let reference = snapshot_ref(&manifest)?;
            entry.insert("snapshotRef".to_owned(), json!(reference));
            snapshots.push(WorkspaceSnapshot {
                workspace_id: id.clone(),
                snapshot_ref: reference,
                manifest,
                files: upload_entries(&paths)?,
            });
        }
        stored.push(Value::Object(entry));
    }
    Ok((stored, snapshots))
}

/// Upload a snapshot's files to the universe `api` addresses, or to the
/// template store, sending only the blobs it lacks and large files in parts,
/// then commit the snapshot there. The runtime must give it the reference
/// the stored content names.
pub(crate) async fn upload_snapshot(
    api: &(impl CasVfsApi + Sync),
    snapshot: &WorkspaceSnapshot,
) -> Result<()> {
    let id = &snapshot.workspace_id;
    upload_file_blobs(api, &snapshot.files, &SnapshotUploadOptions::default())
        .await
        .with_context(|| format!("upload the files of workspace {id}"))?;
    let commit = CasVfsApi::commit_vfs_snapshot(api, &snapshot.manifest)
        .await
        .map_err(api_error)
        .with_context(|| format!("commit the files of workspace {id}"))?;
    anyhow::ensure!(
        commit.snapshot_ref == snapshot.snapshot_ref,
        "the files of workspace {id} were committed as {}, not {}",
        commit.snapshot_ref,
        snapshot.snapshot_ref
    );
    Ok(())
}

/// Whether two manifests hold the same files: names, blob refs, sizes and
/// executable bits compared, media types ignored.
pub(crate) fn same_manifest(a: &VfsSnapshotManifest, b: &VfsSnapshotManifest) -> bool {
    same_directory(&a.root, &b.root)
}

fn same_tree(a: &VfsEntry, b: &VfsEntry) -> bool {
    match (a, b) {
        (VfsEntry::File(a), VfsEntry::File(b)) => {
            a.blob_ref == b.blob_ref && a.size_bytes == b.size_bytes && a.executable == b.executable
        }
        (VfsEntry::Directory(a), VfsEntry::Directory(b)) => same_directory(a, b),
        _ => false,
    }
}

fn same_directory(a: &VfsDirectory, b: &VfsDirectory) -> bool {
    a.entries.len() == b.entries.len()
        && a.entries.iter().all(|(name, entry)| {
            b.entries
                .get(name)
                .is_some_and(|other| same_tree(entry, other))
        })
}

/// Put an entry at a path, creating the folders above it and replacing
/// whatever the path held.
fn put_entry(manifest: &mut VfsSnapshotManifest, path: &str, entry: VfsEntry) -> Result<()> {
    if let Some((parent, _)) = path.rsplit_once('/') {
        create_manifest_directory(manifest, &VfsPath::parse(format!("/{parent}"))?, true)?;
    }
    replace_manifest_entry(manifest, &VfsPath::parse(format!("/{path}"))?, entry)?;
    Ok(())
}

/// The whole workspace a workspace entry's files make: each file, and each
/// directory with its files and the folders their paths imply. No files
/// make an empty workspace.
pub(crate) fn workspace_manifest(paths: &[DeclaredPath]) -> Result<VfsSnapshotManifest> {
    let mut manifest = VfsSnapshotManifest::empty();
    for path in paths {
        if path.directory {
            create_manifest_directory(
                &mut manifest,
                &VfsPath::parse(format!("/{}", path.path))?,
                true,
            )
            .with_context(|| path.path.clone())?;
        }
        for file in &path.files {
            put_entry(&mut manifest, &file.path, VfsEntry::File(file.entry()))
                .with_context(|| file.path.clone())?;
        }
    }
    manifest.validate()?;
    Ok(manifest)
}

/// A managed workspace is attached with `read` only: a profile of the same
/// document that attaches one with `edit` is refused.
pub(crate) fn check_edit_attachments(
    workspaces: &[WorkspaceEntry],
    profiles: &[Value],
) -> Result<()> {
    let managed: BTreeSet<&str> = workspaces
        .iter()
        .filter(|workspace| workspace.managed())
        .map(|workspace| workspace.workspace_id.as_str())
        .collect();
    if managed.is_empty() {
        return Ok(());
    }
    for profile in profiles {
        for attachment in profile["config"]["features"]["vfs"]["workspaces"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(id) = attachment["workspaceId"].as_str()
                && managed.contains(id)
                && attachment["access"] == "edit"
            {
                bail!(
                    "profiles/{}: attaches the managed workspace {id} with edit; managed workspaces are read-only, attach it with `access: read`",
                    profile["profileId"].as_str().unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}

/// A workspace's head: its view and its manifest, or `None` when the
/// workspace does not exist.
async fn read_head(
    api: &HttpAgentApi,
    workspace_id: &str,
) -> Result<Option<(api::VfsWorkspaceView, VfsSnapshotManifest)>> {
    let workspace = match api
        .read_vfs_workspace(api::VfsWorkspaceReadParams {
            workspace_id: workspace_id.to_owned(),
        })
        .await
    {
        Ok(read) => read.workspace,
        Err(error) if error.kind == api::AgentApiErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(api_error(error)).context(format!("read workspace {workspace_id}"));
        }
    };
    let snapshot = api
        .read_vfs_snapshot(api::VfsSnapshotReadParams {
            snapshot_ref: workspace.head_snapshot_ref.clone(),
        })
        .await
        .map_err(api_error)
        .with_context(|| format!("read the head of workspace {workspace_id}"))?;
    let manifest: VfsSnapshotManifest = serde_json::from_value(snapshot.manifest)
        .with_context(|| format!("the head of workspace {workspace_id} is not a manifest"))?;
    Ok(Some((workspace, manifest)))
}

/// What writing a workspace's files takes: the workspace, its name, its
/// files, whether it is created, and whether they are its whole content.
#[derive(Clone, Debug)]
pub(crate) struct WorkspaceContentsWork {
    pub workspace_id: String,
    pub display_name: Option<String>,
    pub paths: Vec<DeclaredPath>,
    pub create: bool,
    pub managed: bool,
}

/// Phase 3 for the contents of a universe document's workspaces, on a
/// direct runtime connection. The workspace steps the planner made say
/// whether a workspace exists: a missing one with files is created with
/// them, and an existing managed one whose head differs from its files has
/// the head replaced. An existing open workspace is never touched.
pub(crate) async fn plan_workspace_contents(
    subject: &str,
    target: &Target,
    workspaces: &[WorkspaceEntry],
    directory: &Path,
    steps: &mut [Step],
) -> Result<()> {
    for workspace in workspaces {
        let id = &workspace.workspace_id;
        let Some(step) = steps
            .iter_mut()
            .find(|step| step.section == "workspaces" && step.id == *id)
        else {
            continue;
        };
        let has_files = workspace
            .files
            .as_ref()
            .is_some_and(|files| !files.is_empty());
        let create = match step.action {
            Action::Create if has_files => true,
            Action::Unchanged if workspace.managed() && target.exists() => false,
            _ => continue,
        };
        let paths = declared_paths(workspace, directory).with_context(|| subject.to_owned())?;
        if !create {
            let wanted = workspace_manifest(&paths)
                .with_context(|| format!("{subject}: workspaces/{id}"))?;
            let differs = read_head(&target.api, id)
                .await
                .with_context(|| subject.to_owned())?
                .is_some_and(|(_, head)| !same_manifest(&head, &wanted));
            if !differs {
                continue;
            }
            step.action = Action::Update;
            step.fields = vec!["files".to_owned()];
        }
        step.work = Some(Work::WorkspaceContents(WorkspaceContentsWork {
            workspace_id: id.clone(),
            display_name: workspace.display_name.clone(),
            paths,
            create,
            managed: workspace.managed(),
        }));
    }
    Ok(())
}

/// Write a workspace's files: the blobs are uploaded once and the snapshot
/// committed, then a missing workspace is created with it, and a managed
/// one has its head replaced with a revision check, read again when another
/// writer moved it meanwhile. An open workspace created meanwhile by someone
/// else keeps what it has.
pub(crate) async fn write_workspace_contents(
    api: &HttpAgentApi,
    work: &WorkspaceContentsWork,
) -> Result<()> {
    let workspace_id = &work.workspace_id;
    upload_file_blobs(
        api,
        &upload_entries(&work.paths)?,
        &SnapshotUploadOptions::default(),
    )
    .await?;
    let manifest = workspace_manifest(&work.paths)?;
    let commit = CasVfsApi::commit_vfs_snapshot(api, &manifest)
        .await
        .map_err(api_error)
        .with_context(|| format!("commit workspace {workspace_id}"))?;
    if work.create {
        match api
            .create_vfs_workspace(api::VfsWorkspaceCreateParams {
                workspace_id: Some(workspace_id.clone()),
                snapshot_ref: Some(commit.snapshot_ref.clone()),
                display_name: work.display_name.clone(),
            })
            .await
        {
            Ok(_) => return Ok(()),
            Err(error) if error.kind == api::AgentApiErrorKind::Conflict && !work.managed => {
                return Ok(());
            }
            Err(error) if error.kind == api::AgentApiErrorKind::Conflict => {}
            Err(error) => {
                return Err(api_error(error))
                    .with_context(|| format!("create workspace {workspace_id}"));
            }
        }
    }
    for attempt in 1..=HEAD_MOVE_ATTEMPTS {
        let (workspace, head) = read_head(api, workspace_id)
            .await?
            .with_context(|| format!("workspace {workspace_id} does not exist"))?;
        if same_manifest(&head, &manifest) {
            return Ok(());
        }
        match api
            .update_vfs_workspace(api::VfsWorkspaceUpdateParams {
                workspace_id: workspace_id.clone(),
                expected_revision: Some(workspace.revision),
                snapshot_ref: commit.snapshot_ref.clone(),
                display_name: None,
            })
            .await
        {
            Ok(_) => return Ok(()),
            Err(error)
                if error.kind == api::AgentApiErrorKind::Conflict
                    && attempt < HEAD_MOVE_ATTEMPTS => {}
            Err(error) => {
                return Err(api_error(error))
                    .with_context(|| format!("replace the head of workspace {workspace_id}"));
            }
        }
    }
    bail!("workspace {workspace_id} kept changing; run `config apply` again")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(text: &str) -> WorkspaceEntry {
        serde_yaml::from_str(text).unwrap()
    }

    #[test]
    fn ids_and_paths_follow_the_platforms_rules() {
        for id in ["team-docs", "a", "0.x_y-z"] {
            assert!(valid_workspace_id(id), "{id}");
        }
        for id in ["", "Team", "-a", "a:b", &"a".repeat(81)] {
            assert!(!valid_workspace_id(id), "{id}");
        }
        for path in [".agents/skills/x", "a", "...", "a/.b/c..d"] {
            assert!(valid_path(path), "{path}");
        }
        for path in [
            "", "/a", "a/", "a//b", "./a", "a/../b", "a\\b", "a\tb", "a\u{7f}",
        ] {
            assert!(!valid_path(path), "{path:?}");
        }
        assert!(paths_overlap("a/b", "a/b/c"));
        assert!(paths_overlap("a/b/c", "a/b"));
        assert!(!paths_overlap("a/b", "a/bc"));
    }

    #[test]
    fn a_workspace_entry_is_refused_with_what_it_gets_wrong() {
        let cases = [
            ("workspaceId: Team\n", "is not a workspace id"),
            ("workspaceId: t\ndisplayName: ''\n", "displayName must be"),
            (
                "workspaceId: t\nfiles:\n  - { path: /a, content: x }\n",
                "is not a valid path",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: a }\n",
                "exactly one of",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: a, content: x, from: ./a }\n",
                "exactly one of",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: a, from: ./a, executable: true }\n",
                "comes from the mode",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: a, contentBase64: 'not base64' }\n",
                "not standard base64",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: a, content: x }\n  - { path: a, content: y }\n",
                "listed twice",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: a, content: x }\n  - { path: a/b, content: y }\n",
                "overlap",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: d, directory: [{ path: a, content: x }, { path: a/b, content: y }] }\n",
                "both a file and a folder",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: d, directory: [{ path: a }] }\n",
                "exactly one of content or contentBase64",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: a, content: \"x\\0\" }\n",
                "workspaces/t:a: text content holds no NUL character",
            ),
            (
                "workspaceId: t\nfiles:\n  - { path: d, directory: [{ path: a, content: \"x\\0\" }] }\n",
                "workspaces/t:d/a: text content holds no NUL character",
            ),
        ];
        for (text, expected) in cases {
            let error = format!("{:#}", check_workspaces(&[workspace(text)]).unwrap_err());
            assert!(error.contains(expected), "{text}: {error}");
        }
        let twice = [workspace("workspaceId: t\n"), workspace("workspaceId: t\n")];
        let error = format!("{:#}", check_workspaces(&twice).unwrap_err());
        assert!(error.contains("lists t twice"), "{error}");
    }

    #[test]
    fn the_platform_stores_a_workspaces_files_as_one_snapshot_named_by_its_ref() {
        let directory = tempfile::tempdir().unwrap();
        let skill = directory.path().join("skills/review");
        std::fs::create_dir_all(skill.join("scripts")).unwrap();
        std::fs::write(skill.join("SKILL.md"), "# Review\n").unwrap();
        std::fs::write(skill.join("scripts/blob.bin"), [0xff, 0x00, 0x01]).unwrap();
        // Larger than any inline limit: the snapshot carries it.
        std::fs::write(
            directory.path().join("data.bin"),
            vec![7u8; 2 * 1024 * 1024],
        )
        .unwrap();
        let declared = workspace(
            "workspaceId: acme-skills\ndisplayName: Acme skills\ncontents: managed\nfiles:\n  - { path: .agents/skills/review, from: skills/review }\n  - { path: data.bin, from: data.bin }\n  - { path: run.sh, content: \"echo\", executable: true }\n",
        );
        let (stored, snapshots) = snapshot_workspaces(
            "template t",
            &[declared.clone(), workspace("workspaceId: scratch\n")],
            directory.path(),
        )
        .unwrap();
        let [snapshot] = snapshots.as_slice() else {
            panic!("one workspace has files: {snapshots:?}");
        };
        assert_eq!(snapshot.workspace_id, "acme-skills");
        assert_eq!(snapshot.manifest.totals.files, 4);
        assert_eq!(snapshot.files.len(), 4);
        assert_eq!(
            stored,
            [
                json!({
                    "workspaceId": "acme-skills",
                    "displayName": "Acme skills",
                    "contents": "managed",
                    "snapshotRef": snapshot.snapshot_ref,
                }),
                json!({ "workspaceId": "scratch" }),
            ]
        );
        // The reference is the one the runtime computes on commit: the
        // blob ref of the manifest's encoding.
        assert_eq!(
            snapshot.snapshot_ref,
            BlobRef::from_bytes(&serde_json::to_vec(&snapshot.manifest).unwrap()).as_str()
        );
        // The same files make the same reference; a changed one another.
        let (again, _) = snapshot_workspaces(
            "template t",
            std::slice::from_ref(&declared),
            directory.path(),
        )
        .unwrap();
        assert_eq!(again[0]["snapshotRef"], stored[0]["snapshotRef"]);
        std::fs::write(skill.join("SKILL.md"), "# Review, changed\n").unwrap();
        let (changed, _) =
            snapshot_workspaces("template t", &[declared], directory.path()).unwrap();
        assert_ne!(changed[0]["snapshotRef"], stored[0]["snapshotRef"]);
    }

    /// The paths a `from` folder declares, relative to the folder.
    #[cfg(unix)]
    fn from_folder(directory: &Path, from: &str) -> Result<Vec<String>> {
        let declared = workspace(&format!(
            "workspaceId: t\nfiles:\n  - {{ path: skill, from: {from} }}\n"
        ));
        let paths = declared_paths(&declared, directory)?;
        Ok(paths[0]
            .files
            .iter()
            .map(|file| file.path.strip_prefix("skill/").unwrap().to_owned())
            .collect())
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_a_from_folder_is_read_as_what_it_points_to() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let skill = directory.path().join("skills/review");
        std::fs::create_dir_all(skill.join("shared")).unwrap();
        std::fs::write(skill.join("shared/SKILL.md"), "# Review\n").unwrap();
        symlink("shared/SKILL.md", skill.join("SKILL.md")).unwrap();
        symlink("shared", skill.join("linked")).unwrap();
        // The folder `from` names may itself be a link.
        symlink("skills/review", directory.path().join("review")).unwrap();
        let expected = ["SKILL.md", "linked/SKILL.md", "shared/SKILL.md"];
        assert_eq!(
            from_folder(directory.path(), "skills/review").unwrap(),
            expected
        );
        assert_eq!(from_folder(directory.path(), "review").unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_a_from_folder_that_leaves_it_or_loops_is_refused() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("outside.md"), "x").unwrap();
        let cases = [
            ("../outside.md", "only a link that stays inside the folder"),
            ("missing.md", "a link to nothing that exists"),
            (".", "links to a folder that contains it"),
        ];
        for (index, (target, expected)) in cases.into_iter().enumerate() {
            let folder = directory.path().join(format!("skill-{index}"));
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("SKILL.md"), "# Skill\n").unwrap();
            symlink(target, folder.join("link")).unwrap();
            let error = format!(
                "{:#}",
                from_folder(directory.path(), &format!("skill-{index}")).unwrap_err()
            );
            assert!(error.contains("workspaces/t:skill"), "{error}");
            assert!(error.contains(expected), "{target}: {error}");
        }
    }

    /// A ConfigMap volume: the files live in a timestamped hidden folder,
    /// reached through `..data`, and the visible names link into it.
    #[cfg(unix)]
    #[test]
    fn a_mounted_configmap_as_a_from_folder_holds_its_visible_names() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let mount = directory.path().join("skill");
        let data = mount.join("..2026_11_13_08_00_00.1234");
        std::fs::create_dir_all(data.join("scripts")).unwrap();
        std::fs::write(data.join("SKILL.md"), "# Skill\n").unwrap();
        std::fs::write(data.join("scripts/run.sh"), "echo\n").unwrap();
        symlink("..2026_11_13_08_00_00.1234", mount.join("..data")).unwrap();
        symlink("..data/SKILL.md", mount.join("SKILL.md")).unwrap();
        symlink("..data/scripts", mount.join("scripts")).unwrap();
        assert_eq!(
            from_folder(directory.path(), "skill").unwrap(),
            ["SKILL.md", "scripts/run.sh"]
        );
    }

    #[test]
    fn a_workspace_entry_makes_the_whole_manifest_compared_by_content_only() {
        let declared = workspace(
            "workspaceId: t\ncontents: managed\nfiles:\n  - { path: docs, directory: [{ path: a/b.md, content: b }, { path: c.md, content: c }] }\n  - { path: run.sh, content: echo, executable: true }\n  - { path: empty, directory: [] }\n",
        );
        assert!(declared.managed());
        let paths = declared_paths(&declared, Path::new(".")).unwrap();
        let manifest = workspace_manifest(&paths).unwrap();
        assert_eq!(manifest.totals.files, 3);
        let root = serde_json::to_value(&manifest).unwrap()["root"]["entries"].clone();
        assert_eq!(
            root["docs"]["entries"]["a"]["entries"]["b.md"]["size_bytes"],
            1
        );
        assert_eq!(root["run.sh"]["executable"], true);
        assert_eq!(root["empty"]["entries"], json!({}));
        // No files make an empty workspace.
        assert!(same_manifest(
            &workspace_manifest(&[]).unwrap(),
            &VfsSnapshotManifest::empty()
        ));
        // Media types are no part of the content; another file is.
        let mut typed: VfsSnapshotManifest =
            serde_json::from_value(serde_json::to_value(&manifest).unwrap()).unwrap();
        if let Some(VfsEntry::File(file)) = typed.root.entries.get_mut("run.sh") {
            file.media_type = Some("text/x-shellscript".to_owned());
        }
        assert!(same_manifest(&typed, &manifest));
        put_entry(
            &mut typed,
            "outside.md",
            VfsEntry::File(paths[1].files[0].entry()),
        )
        .unwrap();
        assert!(!same_manifest(&typed, &manifest));
    }

    #[test]
    fn a_profile_attaches_a_managed_workspace_with_read_only() {
        let workspaces = [
            workspace("workspaceId: skills\ncontents: managed\n"),
            workspace("workspaceId: notes\n"),
        ];
        let profile = |id: &str, access: &str| {
            json!({ "profileId": "analyst", "config": { "features": { "vfs": { "version": 1, "workspaces": [
                { "path": "/w", "workspaceId": id, "access": access },
            ] } } } })
        };
        for allowed in [profile("skills", "read"), profile("notes", "edit")] {
            check_edit_attachments(&workspaces, &[allowed]).unwrap();
        }
        let error = format!(
            "{:#}",
            check_edit_attachments(&workspaces, &[profile("skills", "edit")]).unwrap_err()
        );
        assert!(
            error.contains("profiles/analyst: attaches the managed workspace skills with edit"),
            "{error}"
        );
    }
}
