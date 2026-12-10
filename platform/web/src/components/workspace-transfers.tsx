import {
  createContext,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
  type DragEvent,
} from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { DeleteIcon, DownloadIcon, EditFilesIcon, EditIcon, FolderClosedIcon, FolderIcon, LoadingIcon, MoreIcon, NewFileIcon, NewFolderIcon, SelectModeIcon, UploadFolderIcon, UploadIcon } from "@/icons";
import {
  DEFAULT_WORKSPACE_UPLOAD_LIMITS,
  formatUploadBytes,
  validWorkspaceTransferPath,
  workspaceUploadConflicts,
  renameWorkspaceEntry,
  moveWorkspaceEntry,
  moveWorkspaceEntries,
  topLevelWorkspacePaths,
  workspaceParentPath,
  workspaceRenameSchema,
} from "@lightspeed-ai/platform-shared";
import { api, ApiError, type VfsDirEntry, type VfsTreeEntry, type WorkspaceTree, type WorkspaceRow } from "@/api";
import { useActionPermissions } from "@/lib/permissions";
import { templateLockRefusal, useTemplateOwnership, workspaceOwnerLabel, type WorkspaceOwner } from "@/lib/templates";
import {
  directoryEntries,
  droppedEntries,
  selectedFiles,
  uploadPayload,
  stageWorkspaceFiles,
  validateUploadEntries,
  workspaceBaseUrl,
  type UploadDirectoryHandle,
  type UploadEntry,
} from "@/lib/workspace-transfers";
import { Button, useInButtonGroup } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import {
  LIST_CHECKBOX_INSET_CLASS,
  ListPaneToolbar,
  ListSelectionButtons,
  type ListSelectionAction,
} from "@/components/list-pane";
import { WithTooltip } from "@/components/ui/tooltip";
import { Input } from "@/components/ui/input";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { ContextMenu, ContextMenuContent, ContextMenuTrigger } from "@/components/ui/context-menu";
import { saveDownload } from "@/lib/blob-preview";
import { cn } from "@/lib/utils";

type UploadReview = {
  entries: UploadEntry[];
  conflicts: string[];
  revision?: number;
  error?: string;
};
type DeleteReview = {
  path: string;
  directory: boolean;
  revision: number;
  error?: string;
};
/// Several selected entries, deleted together after one confirmation.
type BulkDeletion = { paths: string[]; revision: number; error?: string };
/// Several selected entries on their way to the folder picked for them
/// (null until one is), from the workspace as it was when the move began.
type BulkMove = {
  paths: string[];
  snapshot: WorkspaceTree;
  parent: string | null;
  error?: string;
};
/// What a drag moves: one entry, or the whole selection (`batch`), from
/// the workspace as it was when the drag began.
type DraggedEntries = { paths: string[]; batch: boolean; snapshot: WorkspaceTree };
const workspaceEntryDragType = "application/x-lightspeed-workspace-entry";

/// The files list's selection mode: which entries are ticked, and what can
/// be done with them.
export interface WorkspaceSelection {
  selecting: boolean;
  selected: ReadonlySet<string>;
  /** How many ticked entries are still in the workspace. */
  count: number;
  /** Every top-level entry ticked. */
  allSelected: boolean;
  start: () => void;
  /** Leaves selection mode, clearing the selection. */
  exit: () => void;
  toggle: (path: string) => void;
  /** Ticks every top-level entry (and so everything), or clears the selection. */
  selectAll: (all: boolean) => void;
  actions: readonly ListSelectionAction[];
}

const Transfers = createContext<{
  canDrag: boolean;
  /** The template or universe document that owns the workspace. A managed
   * workspace is read-only throughout; an owned workspace, managed or open,
   * is not renamed or deleted. */
  owner: WorkspaceOwner | undefined;
  startDrag: (event: DragEvent, path: string) => void;
  choose: (folder: boolean, target: string, replacement?: boolean) => void;
  download: (path: string, directory: boolean) => void;
  remove: (path: string, directory: boolean) => void;
  removeWorkspace: () => void;
  renameWorkspace: () => void;
  canConfigureWorkspace: boolean;
  newFolder: (parent: string) => void;
  newFile: (parent: string) => void;
  rename: (path: string, directory: boolean) => void;
  dragTarget: string | null;
  selection: WorkspaceSelection;
  canUpload: boolean;
  busy: boolean;
  downloading: boolean;
  activity: string | null;
} | null>(null);

export function WorkspaceTransfers({
  universeId,
  workspaceId,
  onRemoved,
  onRenamed,
  onNewFile,
  onWorkspaceRemoved,
  children,
}: {
  universeId: string;
  workspaceId?: string;
  onRemoved?: (path: string) => void;
  onRenamed?: (from: string, to: string, revision: { before: number; after: number }) => void;
  onNewFile?: (parent: string, revision: number) => void;
  onWorkspaceRemoved?: () => void;
  children: ReactNode;
}) {
  const permissions = useActionPermissions(universeId);
  const queryClient = useQueryClient();
  const baseUrl = workspaceBaseUrl(universeId, workspaceId ?? "");
  const treeKey = ["workspace-tree", universeId, workspaceId];
  const tree = useQuery({
    queryKey: treeKey,
    queryFn: () => api<WorkspaceTree>("GET", `${baseUrl}/tree`),
    enabled: !!workspaceId,
  });
  // A workspace a template or the universe document owns: a managed one is
  // read-only, so nothing that writes is offered, and no owned one is
  // renamed or deleted. The Platform refuses those writes regardless.
  const ownership = useTemplateOwnership(universeId);
  const owner = workspaceId ? ownership.workspaceOwner(workspaceId) : undefined;
  const canUpload =
    !!workspaceId && !!tree.data && permissions.can("useResource") && owner?.contents !== "managed";
  const uploadLimits = tree.data?.uploadLimits ?? DEFAULT_WORKSPACE_UPLOAD_LIMITS;
  const canConfigureWorkspace =
    !!workspaceId && !!tree.data && permissions.can("configureResource");
  const filesInput = useRef<HTMLInputElement>(null);
  const folderInput = useRef<HTMLInputElement>(null);
  const replacementInput = useRef<HTMLInputElement>(null);
  const target = useRef("");
  const dragDepth = useRef(0);
  const draggedEntry = useRef<DraggedEntries | null>(null);
  const [movingEntry, setMovingEntry] = useState(false);
  const uploadLock = useRef(false);
  const [dragTarget, setDragTarget] = useState<string | null>(null);
  const [review, setReview] = useState<UploadReview | null>(null);
  const [deletion, setDeletion] = useState<DeleteReview | null>(null);
  const [selecting, setSelecting] = useState(false);
  const [ticked, setTicked] = useState<ReadonlySet<string>>(() => new Set());
  const [bulkDeletion, setBulkDeletion] = useState<BulkDeletion | null>(null);
  const [bulkMove, setBulkMove] = useState<BulkMove | null>(null);
  const [workspaceDeletion, setWorkspaceDeletion] = useState<{
    name: string;
    error?: string;
  } | null>(null);
  const [workspaceRenaming, setWorkspaceRenaming] = useState<{
    name: string;
    originalName: string;
    revision: number;
    error?: string;
  } | null>(null);
  const [renaming, setRenaming] = useState<{
    path: string;
    directory: boolean;
    name: string;
    snapshot: WorkspaceTree;
    error?: string;
  } | null>(null);
  const [folder, setFolder] = useState<{
    parent: string;
    name: string;
    error?: string;
  } | null>(null);
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [downloading, setDownloading] = useState(false);
  const activeUpload = useRef<AbortController | null>(null);
  const [uploadPanel, setUploadPanel] = useState(false);
  const [publishing, setPublishing] = useState(false);
  const [fileProgress, setFileProgress] = useState<{
    path: string;
    index: number;
    count: number;
    transferred: number;
    total: number;
  } | null>(null);
  const [confirmation, setConfirmation] = useState("");
  useEffect(() => () => activeUpload.current?.abort(), [universeId, workspaceId]);
  useEffect(() => {
    if (!confirmation) return;
    const timer = setTimeout(() => setConfirmation(""), 4000);
    return () => clearTimeout(timer);
  }, [confirmation]);
  useEffect(() => {
    if (!busy) return;
    const warn = (event: BeforeUnloadEvent) => {
      if (activeUpload.current) { event.preventDefault(); event.returnValue = ""; }
    };
    const navigate = (event: MouseEvent) => {
      const link = event.target instanceof Element && event.target.closest("a[href]");
      if (!activeUpload.current || !(link instanceof HTMLAnchorElement) || link.download ||
          link.target === "_blank" || event.metaKey || event.ctrlKey || event.shiftKey) return;
      if (!window.confirm("Leave this page while the upload is in progress?")) {
        event.preventDefault();
        event.stopPropagation();
      }
    };
    const traverse = (event: NavigateEvent) => {
      if (activeUpload.current && event.navigationType === "traverse" && event.cancelable &&
          !window.confirm("Leave this page while the upload is in progress?")) event.preventDefault();
    };
    window.navigation?.addEventListener("navigate", traverse);
    window.addEventListener("beforeunload", warn);
    document.addEventListener("click", navigate, true);
    return () => {
      window.navigation?.removeEventListener("navigate", traverse);
      window.removeEventListener("beforeunload", warn);
      document.removeEventListener("click", navigate, true);
    };
  }, [busy]);
  const invalidate = () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: treeKey }),
      queryClient.invalidateQueries({
        queryKey: ["workspace-file", universeId, workspaceId],
      }),
      queryClient.invalidateQueries({ queryKey: ["workspaces", universeId] }),
    ]);

  // Paths are fixed by the invoked menu or drop target. Only collisions and
  // failures need a dialog; a normal upload goes straight to one atomic commit.
  const upload = async (
    readEntries: (signal: AbortSignal) => Promise<UploadEntry[]>,
    approvedRevision?: number,
  ) => {
    if (!canUpload || uploadLock.current) return;
    uploadLock.current = true;
    setBusy(true);
    const controller = new AbortController();
    activeUpload.current = controller;
    const timer = setTimeout(() => setUploadPanel(true), 300);
    setPublishing(false);
    setFileProgress(null);
    setConfirmation("");
    setProgress("Preparing upload…");
    setError(null);
    let entries: UploadEntry[] = [];
    let attempted = false;
    try {
      entries = await readEntries(controller.signal);
      controller.signal.throwIfAborted();
      validateUploadEntries(entries, uploadLimits);
      let revision = approvedRevision;
      if (revision === undefined) {
        const latest = await api<WorkspaceTree>("GET", `${baseUrl}/tree`);
        controller.signal.throwIfAborted();
        queryClient.setQueryData(treeKey, latest);
        revision = latest.workspace.revision;
        const conflicts = workspaceUploadConflicts(latest.manifest, entries);
        if (conflicts.length) {
          setReview({ entries, conflicts, revision });
          return;
        }
      }
      controller.signal.throwIfAborted();
      setReview(null);
      const files = entries.filter(item => item.kind === "file");
      const total = files.reduce((sum, item) => sum + item.file.size, 0);
      let transferred = 0;
      const staged = import.meta.env.MODE === "demo"
        ? (await uploadPayload(entries, "", revision, approvedRevision !== undefined,
          done => setProgress(`Preparing ${done} of ${entries.length}…`), uploadLimits, controller.signal)).entries
        : await stageWorkspaceFiles(universeId, entries, controller.signal, event => {
          // Hashing reads local bytes. A retried part can report the same bytes again.
          const fileBytes = event.phase === "hashing" ? 0 : event.bytes;
          transferred = Math.max(transferred, event.completedBytes + fileBytes);
          setFileProgress({ path: event.path, index: event.index, count: files.length, transferred, total });
          setProgress({ hashing: "Reading file", uploading: "Uploading file", composing: "Assembling file" }[event.phase]);
        });
      controller.signal.throwIfAborted();
      setPublishing(true);
      setFileProgress(null);
      setProgress("Publishing workspace…");
      attempted = true;
      await api("POST", `${baseUrl}/upload`, { entries: staged, expectedRevision: revision, replace: approvedRevision !== undefined });
      setConfirmation(`Uploaded ${files.length} ${files.length === 1 ? "file" : "files"} to /${target.current}`);
      setReview(null);
    } catch (error) {
      if ((error as Error).name !== "AbortError") {
        setReview({
          entries,
          conflicts: [],
          error:
            error instanceof ApiError && error.status === 409 && !templateLockRefusal(error)
              ? `${error.message} Retry to check the latest files before continuing.`
              : (error as Error).message,
        });
      }
    } finally {
      clearTimeout(timer);
      activeUpload.current = null;
      setUploadPanel(false);
      if (attempted) await invalidate();
      uploadLock.current = false;
      setBusy(false);
    }
  };
  const into = (entries: UploadEntry[], path: string) =>
    entries.map((entry) => ({
      ...entry,
      path: path ? `${path}/${entry.path}` : entry.path,
    }));
  const choose = (folder: boolean, path: string, replacement = false) => {
    if (!canUpload || uploadLock.current) return;
    const picker = (
      window as unknown as {
        showDirectoryPicker?: (options: {
          mode: "read";
        }) => Promise<UploadDirectoryHandle>;
      }
    ).showDirectoryPicker;
    target.current = path;
    if (folder && picker) {
      // Invoke the picker during the click's user activation, before awaiting.
      const selection = picker.call(window, { mode: "read" });
      void upload(async signal =>
        into(await directoryEntries(await selection, uploadLimits, signal), path),
      );
      return;
    }
    (replacement
      ? replacementInput
      : folder
        ? folderInput
        : filesInput
    ).current?.click();
  };
  const dropTarget = (event: DragEvent) =>
    (event.target as Element).closest<HTMLElement>("[data-workspace-folder]")
      ?.dataset.workspaceFolder ?? "";
  const canDrag =
    canUpload && !busy && !review && !deletion && !folder && !bulkDeletion &&
    !bulkMove && !renaming && !workspaceDeletion && !workspaceRenaming && !error;
  // The ticked entries still in the workspace, and what a batch acts on:
  // those not inside another ticked folder.
  const rootEntries = tree.data?.manifest.root.entries;
  const present = useMemo(
    () => (rootEntries ? [...ticked].filter((path) => entryAt(rootEntries, path)) : []),
    [rootEntries, ticked],
  );
  const targets = useMemo(() => topLevelWorkspacePaths(present), [present]);
  const exitSelecting = () => {
    setSelecting(false);
    setTicked(new Set());
  };
  const internalDrag = (event: DragEvent) =>
    event.dataTransfer.types.includes(workspaceEntryDragType);
  const resetDrag = () => {
    dragDepth.current = 0;
    draggedEntry.current = null;
    setMovingEntry(false);
    setDragTarget(null);
  };
  const allowedTarget = (event: DragEvent): string | null => {
    if (!canDrag) return null;
    const parent = dropTarget(event);
    if (internalDrag(event)) {
      const source = draggedEntry.current;
      if (
        !source ||
        !(event.target as Element).closest(
          "[data-workspace-folder], [data-workspace-root]",
        )
      )
        return null;
      // Not into a moving folder, and not where everything already is.
      if (
        source.paths.some((path) => parent === path || parent.startsWith(`${path}/`)) ||
        source.paths.every((path) => workspaceParentPath(path) === parent)
      )
        return null;
    }
    return parent;
  };
  const startDrag = (event: DragEvent, path: string) => {
    if (!canDrag || !tree.data) {
      event.preventDefault();
      return;
    }
    // A selected row takes the whole selection with it.
    const batch = selecting && ticked.has(path) && targets.length > 0;
    event.stopPropagation();
    event.dataTransfer.setData(workspaceEntryDragType, path);
    event.dataTransfer.effectAllowed = "move";
    draggedEntry.current = { paths: batch ? targets : [path], batch, snapshot: tree.data };
    setMovingEntry(true);
  };
  const move = async (
    source: { path: string; snapshot: WorkspaceTree },
    parent: string,
  ) => {
    if (!canDrag || uploadLock.current) return;
    uploadLock.current = true;
    setBusy(true);
    setProgress("Moving…");
    setError(null);
    let attempted = false;
    try {
      const { path, snapshot } = source;
      const destination = [parent, path.split("/").at(-1)!]
        .filter(Boolean)
        .join("/");
      const manifest = moveWorkspaceEntry(snapshot.manifest, path, destination);
      attempted = true;
      const result = await api<Pick<WorkspaceTree, "workspace">>(
        "POST",
        `${baseUrl}/move`,
        { path, destination, expectedRevision: snapshot.workspace.revision },
      );
      applyRelocation(snapshot, result.workspace, manifest, [{ from: path, to: destination }]);
    } catch (error) {
      setError(`Move failed: ${(error as Error).message}`);
    } finally {
      if (attempted) await invalidate();
      uploadLock.current = false;
      setBusy(false);
    }
  };
  const drop = (event: DragEvent) => {
    if (!internalDrag(event) && !event.dataTransfer.types.includes("Files")) return;
    event.preventDefault();
    const path = allowedTarget(event);
    const source = draggedEntry.current;
    resetDrag();
    if (path === null || uploadLock.current) return;
    if (internalDrag(event)) {
      if (source?.batch)
        void moveSelection(source.paths, path, source.snapshot).then((failure) => {
          if (failure) setError(`Move failed: ${failure}`);
        });
      else if (source) void move({ path: source.paths[0]!, snapshot: source.snapshot }, path);
      return;
    }
    // Capture browser drag entries before the event's data store is cleared.
    target.current = path;
    const transfer = event.dataTransfer;
    void upload(async signal => into(await droppedEntries(transfer, uploadLimits, signal), path));
  };
  const confirmDelete = async () => {
    if (!deletion || uploadLock.current) return;
    uploadLock.current = true;
    setBusy(true);
    setProgress("Deleting…");
    try {
      await api(
        "DELETE",
        `${baseUrl}/entries?${new URLSearchParams({ path: deletion.path, expectedRevision: String(deletion.revision) })}`,
      );
      onRemoved?.(deletion.path);
      setDeletion(null);
    } catch (error) {
      setDeletion({ ...deletion, error: (error as Error).message });
    } finally {
      await invalidate();
      uploadLock.current = false;
      setBusy(false);
    }
  };
  // Several entries: one request, one new revision, or none.
  const confirmBulkDelete = async () => {
    if (!bulkDeletion || uploadLock.current) return;
    uploadLock.current = true;
    setBusy(true);
    setProgress("Deleting…");
    try {
      await api("POST", `${baseUrl}/entries/delete`, {
        paths: bulkDeletion.paths,
        expectedRevision: bulkDeletion.revision,
      });
      for (const path of bulkDeletion.paths) onRemoved?.(path);
      setBulkDeletion(null);
      exitSelecting();
    } catch (error) {
      setBulkDeletion({ ...bulkDeletion, error: (error as Error).message });
    } finally {
      await invalidate();
      uploadLock.current = false;
      setBusy(false);
    }
  };
  /// Moves entries, names kept, into `parent` as one commit; says why it
  /// could not, or null once moved (and selection mode is left).
  const moveSelection = async (
    paths: string[],
    parent: string,
    snapshot: WorkspaceTree,
  ): Promise<string | null> => {
    if (!canUpload || uploadLock.current) return null;
    uploadLock.current = true;
    setBusy(true);
    setProgress("Moving…");
    let attempted = false;
    try {
      const manifest = moveWorkspaceEntries(snapshot.manifest, paths, parent);
      attempted = true;
      const result = await api<Pick<WorkspaceTree, "workspace">>(
        "POST",
        `${baseUrl}/entries/move`,
        { paths, parent, expectedRevision: snapshot.workspace.revision },
      );
      const moves = topLevelWorkspacePaths(paths)
        .filter((path) => workspaceParentPath(path) !== parent)
        .map((from) => ({ from, to: [parent, from.split("/").at(-1)!].filter(Boolean).join("/") }));
      applyRelocation(snapshot, result.workspace, manifest, moves);
      exitSelecting();
      return null;
    } catch (error) {
      return (error as Error).message;
    } finally {
      if (attempted) await invalidate();
      uploadLock.current = false;
      setBusy(false);
    }
  };
  const confirmBulkMove = async () => {
    if (!bulkMove || bulkMove.parent === null) return;
    const failure = await moveSelection(bulkMove.paths, bulkMove.parent, bulkMove.snapshot);
    setBulkMove(failure ? { ...bulkMove, error: failure } : null);
  };
  const selectionActions: ListSelectionAction[] = [
    {
      key: "move",
      label: "Move",
      icon: <FolderIcon />,
      count: targets.length,
      disabled: busy,
      onSelect: () => {
        if (canUpload && !busy && tree.data && targets.length)
          setBulkMove({ paths: targets, snapshot: tree.data, parent: null });
      },
    },
    {
      key: "delete",
      label: "Delete",
      icon: <DeleteIcon />,
      count: targets.length,
      destructive: true,
      disabled: busy,
      onSelect: () => {
        if (canUpload && !busy && tree.data && targets.length)
          setBulkDeletion({ paths: targets, revision: tree.data.workspace.revision });
      },
    },
  ];
  const rootPaths = rootEntries ? Object.keys(rootEntries) : [];
  const selection: WorkspaceSelection = {
    selecting: selecting && canUpload,
    selected: ticked,
    count: present.length,
    allSelected: rootPaths.length > 0 && rootPaths.every((path) => ticked.has(path)),
    start: () => {
      if (canUpload) setSelecting(true);
    },
    exit: exitSelecting,
    toggle: (path) =>
      setTicked((current) => {
        const next = new Set(current);
        if (next.has(path)) next.delete(path);
        else next.add(path);
        return next;
      }),
    selectAll: (all) => setTicked(new Set(all ? rootPaths : [])),
    actions: selectionActions,
  };
  const confirmDeleteWorkspace = async () => {
    if (!workspaceDeletion || !canConfigureWorkspace || uploadLock.current)
      return;
    uploadLock.current = true;
    setBusy(true);
    setProgress("Deleting workspace…");
    try {
      await api("DELETE", baseUrl);
      queryClient.setQueryData<WorkspaceRow[]>(
        ["workspaces", universeId],
        (rows) => rows?.filter((row) => row.workspaceId !== workspaceId),
      );
      setWorkspaceDeletion(null);
      onWorkspaceRemoved?.();
      await queryClient.invalidateQueries({
        queryKey: ["workspaces", universeId],
      });
    } catch (error) {
      setWorkspaceDeletion({
        ...workspaceDeletion,
        error: (error as Error).message,
      });
    } finally {
      uploadLock.current = false;
      setBusy(false);
    }
  };
  const confirmRenameWorkspace = async () => {
    if (!workspaceRenaming || !canConfigureWorkspace || uploadLock.current)
      return;
    const body = workspaceRenameSchema.safeParse({
      displayName: workspaceRenaming.name,
      expectedRevision: workspaceRenaming.revision,
    });
    if (!body.success) {
      setWorkspaceRenaming({
        ...workspaceRenaming,
        error: "Enter a workspace name between 1 and 100 characters.",
      });
      return;
    }
    uploadLock.current = true;
    setBusy(true);
    setProgress("Renaming workspace…");
    try {
      const { workspace } = await api<Pick<WorkspaceTree, "workspace">>(
        "PATCH",
        baseUrl,
        body.data,
      );
      queryClient.setQueryData<WorkspaceTree>(treeKey, (current) =>
        current && current.workspace.revision <= workspace.revision
          ? { ...current, workspace }
          : current,
      );
      queryClient.setQueryData<WorkspaceRow[]>(
        ["workspaces", universeId],
        (rows) =>
          rows?.map((row) =>
            row.workspaceId === workspaceId &&
            row.revision <= workspace.revision
              ? workspace
              : row,
          ),
      );
      setWorkspaceRenaming(null);
    } catch (error) {
      setWorkspaceRenaming({
        ...workspaceRenaming,
        error: (error as Error).message,
      });
    } finally {
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: treeKey }),
        queryClient.invalidateQueries({ queryKey: ["workspaces", universeId] }),
      ]);
      uploadLock.current = false;
      setBusy(false);
    }
  };
  const createFolder = async () => {
    if (!folder || !canUpload || uploadLock.current) return;
    const name = folder.name.trim();
    if (!validWorkspaceTransferPath(name) || name.includes("/")) {
      setFolder({
        ...folder,
        error:
          "Enter a folder name without slashes or control characters. The names “.” and “..” aren’t allowed.",
      });
      return;
    }
    uploadLock.current = true;
    setBusy(true);
    setProgress("Creating folder…");
    let attempted = false;
    try {
      const latest = await api<WorkspaceTree>("GET", `${baseUrl}/tree`);
      queryClient.setQueryData(treeKey, latest);
      let entries = latest.manifest.root.entries;
      for (const segment of folder.parent ? folder.parent.split("/") : []) {
        const entry = Object.hasOwn(entries, segment)
          ? entries[segment]
          : undefined;
        if (entry?.kind !== "directory")
          throw new Error("The parent folder no longer exists.");
        entries = entry.entries;
      }
      if (Object.hasOwn(entries, name))
        throw new Error("A file or folder with this name already exists.");
      attempted = true;
      await api("POST", `${baseUrl}/upload`, {
        expectedRevision: latest.workspace.revision,
        replace: false,
        entries: [
          {
            kind: "directory",
            path: folder.parent ? `${folder.parent}/${name}` : name,
          },
        ],
      });
      setFolder(null);
    } catch (error) {
      setFolder({ ...folder, error: (error as Error).message });
    } finally {
      if (attempted) await invalidate();
      uploadLock.current = false;
      setBusy(false);
    }
  };
  const applyRelocation = (
    snapshot: WorkspaceTree,
    workspace: WorkspaceTree["workspace"],
    manifest: WorkspaceTree["manifest"],
    moves: Array<{ from: string; to: string }>,
  ) => {
    // Keep the open editor's content available while its URL changes.
    for (const [key, data] of queryClient.getQueriesData({
      queryKey: ["workspace-file", universeId, workspaceId],
    })) {
      const oldPath = key[3];
      const move = typeof oldPath === "string"
        ? moves.find(({ from }) => oldPath === from || oldPath.startsWith(`${from}/`))
        : undefined;
      if (move) {
        queryClient.setQueryData(
          [
            ...key.slice(0, 3),
            move.to + (oldPath as string).slice(move.from.length),
            ...key.slice(4),
          ],
          data,
        );
      }
    }
    queryClient.setQueryData(treeKey, {
      ...snapshot,
      workspace,
      manifest,
    });
    for (const { from, to } of moves)
      onRenamed?.(from, to, { before: snapshot.workspace.revision, after: workspace.revision });
  };
  const confirmRename = async () => {
    if (!renaming || !canUpload || uploadLock.current) return;
    uploadLock.current = true;
    setBusy(true);
    setProgress("Renaming…");
    let attempted = false;
    try {
      const { path, name, snapshot } = renaming;
      const manifest = renameWorkspaceEntry(snapshot.manifest, path, name);
      attempted = true;
      const result = await api<Pick<WorkspaceTree, "workspace">>(
        "POST",
        `${baseUrl}/rename`,
        {
          path,
          name,
          expectedRevision: snapshot.workspace.revision,
        },
      );
      const destination = [...path.split("/").slice(0, -1), name].join("/");
      applyRelocation(snapshot, result.workspace, manifest, [{ from: path, to: destination }]);
      setRenaming(null);
    } catch (error) {
      setRenaming({ ...renaming, error: (error as Error).message });
    } finally {
      if (attempted) await invalidate();
      uploadLock.current = false;
      setBusy(false);
    }
  };
  const download = async (path: string, directory: boolean) => {
    if (downloading) return;
    setDownloading(true);
    setError(null);
    try {
      const params = new URLSearchParams({ path });
      if (tree.data?.workspace.headSnapshotRef) params.set("snapshotRef", tree.data.workspace.headSnapshotRef);
      const url = `${baseUrl}/download?${params}`;
      // Validate the path before handing the attachment to the browser's download manager.
      if (import.meta.env.MODE !== "demo") {
        const response = await fetch(url, { method: "HEAD", credentials: "same-origin" });
        if (!response.ok) throw new ApiError(response.status, null);
      }
      await saveDownload(url, `${path.split("/").at(-1) || workspaceId}${directory ? ".zip" : ""}`);
    } catch (error) {
      setError(`Download failed: ${(error as Error).message}`);
    } finally {
      setDownloading(false);
    }
  };
  const selected = (files: FileList | null, replacement = false) => {
    if (!files?.length) return;
    const path = target.current;
    const entries = replacement
      ? [{ kind: "file" as const, path, file: files[0]! }]
      : into(selectedFiles(files), path);
    void upload(async () => entries);
  };
  return (
    <Transfers.Provider
      value={{
        canDrag,
        owner,
        startDrag,
        choose,
        download,
        dragTarget,
        selection,
        newFolder: (parent) => {
          if (canUpload && !busy) setFolder({ parent, name: "" });
        },
        newFile: (parent) => {
          if (canUpload && !busy && tree.data)
            onNewFile?.(parent, tree.data.workspace.revision);
        },
        rename: (path, directory) => {
          if (canUpload && !busy && tree.data)
            setRenaming({
              path,
              directory,
              name: path.split("/").at(-1)!,
              snapshot: tree.data,
            });
        },
        canUpload,
        canConfigureWorkspace,
        renameWorkspace: () => {
          if (canConfigureWorkspace && !busy && !owner && tree.data) {
            const name = tree.data.workspace.displayName || workspaceId!;
            setWorkspaceRenaming({
              name,
              originalName: name,
              revision: tree.data.workspace.revision,
            });
          }
        },
        removeWorkspace: () => {
          if (canConfigureWorkspace && !busy && !owner)
            setWorkspaceDeletion({
              name: tree.data!.workspace.displayName || workspaceId!,
            });
        },
        busy,
        downloading,
        activity: busy ? progress : downloading ? "Preparing download…" : null,
        remove: (path, directory) => {
          if (canUpload && !busy && tree.data) {
            setError(null);
            setDeletion({
              path,
              directory,
              revision: tree.data.workspace.revision,
            });
          }
        },
      }}
    >
      <div
        className="relative flex min-h-0 flex-1 flex-col"
        onDragEnter={(event) => {
          if (internalDrag(event) || event.dataTransfer.types.includes("Files")) {
            event.preventDefault();
            dragDepth.current++;
            setDragTarget(allowedTarget(event));
          }
        }}
        onDragOver={(event) => {
          if (internalDrag(event) || event.dataTransfer.types.includes("Files")) {
            event.preventDefault();
            const path = allowedTarget(event);
            event.dataTransfer.dropEffect =
              path === null ? "none" : internalDrag(event) ? "move" : "copy";
            setDragTarget(path);
          }
        }}
        onDragLeave={() => {
          dragDepth.current = Math.max(0, dragDepth.current - 1);
          if (!dragDepth.current) setDragTarget(null);
        }}
        onDrop={drop}
        onDragEnd={resetDrag}
      >
        {children}
        {uploadPanel && <section aria-label="Workspace upload" className="absolute inset-x-3 bottom-3 z-20 mx-auto grid max-w-md gap-2 rounded-lg border bg-popover p-3 shadow-md">
          <div className="flex items-center justify-between gap-3">
            <span className="truncate text-sm font-medium">Upload to /{target.current}</span>
            {!publishing && <Button size="sm" variant="ghost" onClick={() => activeUpload.current?.abort()}>Cancel</Button>}
          </div>
          {fileProgress && (
            <div className="flex items-baseline justify-between gap-3">
              <span className="min-w-0 text-sm [overflow-wrap:anywhere]">{fileProgress.path}</span>
              {fileProgress.count > 1 && (
                <span className="shrink-0 text-xs text-muted-foreground">File {fileProgress.index} of {fileProgress.count}</span>
              )}
            </div>
          )}
          {fileProgress && fileProgress.total > 0 && (
            <progress aria-label="Upload progress" className="h-1.5 w-full" max={fileProgress.total} value={fileProgress.transferred} />
          )}
          <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1 text-xs text-muted-foreground">
            <span role="status">{progress}</span>
            {fileProgress && fileProgress.total > 0 && (
              <span className="tabular-nums">{formatUploadBytes(fileProgress.transferred)} of {formatUploadBytes(fileProgress.total)}</span>
            )}
          </div>
        </section>}
        {confirmation && <div role="status" className="absolute bottom-3 right-3 z-20 rounded-lg border bg-popover px-3 py-2 text-sm shadow-md">{confirmation}</div>}
        {dragTarget !== null && (
          <div className="pointer-events-none absolute inset-x-3 bottom-3 z-20 flex justify-center">
            <div
              role="status"
              className="flex min-w-0 max-w-full items-center gap-2 rounded-lg border border-primary/40 bg-popover px-3 py-2 text-sm text-popover-foreground shadow-md"
            >
              <UploadFolderIcon className="size-4 shrink-0 text-primary" />
              <span className="min-w-0 break-words">
                {movingEntry ? "Drop to move into" : "Drop to upload into"}{" "}
                <span className="font-medium [overflow-wrap:anywhere]">
                  {dragTarget ? `/${dragTarget}` : "workspace root /"}
                </span>
              </span>
            </div>
          </div>
        )}
        <input
          ref={filesInput}
          type="file"
          multiple
          hidden
          aria-label="Select files to upload"
          onChange={(event) => {
            selected(event.target.files);
            event.target.value = "";
          }}
        />
        <input
          ref={folderInput}
          type="file"
          multiple
          {...{ webkitdirectory: "" }}
          hidden
          aria-label="Select folder to upload"
          onChange={(event) => {
            selected(event.target.files);
            event.target.value = "";
          }}
        />
        <input
          ref={replacementInput}
          type="file"
          hidden
          aria-label="Select replacement file"
          onChange={(event) => {
            selected(event.target.files, true);
            event.target.value = "";
          }}
        />
        <Dialog
          open={!!renaming}
          onOpenChange={(open) => {
            if (!open && !busy) setRenaming(null);
          }}
        >
          <DialogContent>
            <form
              className="grid gap-4"
              onSubmit={(event) => {
                event.preventDefault();
                void confirmRename();
              }}
            >
              <DialogHeader>
                <DialogTitle>
                  Rename {renaming?.directory ? "folder" : "file"}
                </DialogTitle>
                <DialogDescription>
                  Choose a new name for “{renaming?.path}”.
                </DialogDescription>
              </DialogHeader>
              <label className="grid gap-2 text-sm">
                {renaming?.directory ? "Folder name" : "File name"}
                <Input
                  autoFocus
                  required
                  value={renaming?.name ?? ""}
                  disabled={busy}
                  onFocus={(event) => {
                    const input = event.currentTarget;
                    const extension = input.value.lastIndexOf(".");
                    input.setSelectionRange(
                      0,
                      !renaming?.directory && extension > 0
                        ? extension
                        : input.value.length,
                    );
                  }}
                  onChange={(event) => {
                    if (renaming)
                      setRenaming({
                        ...renaming,
                        name: event.target.value,
                        error: undefined,
                      });
                  }}
                />
              </label>
              {renaming?.error && (
                <p role="alert" className="text-sm text-destructive">
                  {renaming.error}
                </p>
              )}
              <DialogFooter>
                <Button
                  type="button"
                  variant="outline"
                  disabled={busy}
                  onClick={() => setRenaming(null)}
                >
                  Cancel
                </Button>
                <Button
                  type="submit"
                  disabled={
                    busy ||
                    !renaming?.name.trim() ||
                    renaming.name === renaming.path.split("/").at(-1)
                  }
                >
                  {busy ? "Renaming…" : "Rename"}
                </Button>
              </DialogFooter>
            </form>
          </DialogContent>
        </Dialog>
        <Dialog
          open={!!folder}
          onOpenChange={(open) => {
            if (!open && !busy) setFolder(null);
          }}
        >
          <DialogContent>
            <form
              className="grid gap-4"
              onSubmit={(event) => {
                event.preventDefault();
                void createFolder();
              }}
            >
              <DialogHeader>
                <DialogTitle>New folder</DialogTitle>
                <DialogDescription>
                  Create a folder in {folder?.parent || "the workspace root"}.
                </DialogDescription>
              </DialogHeader>
              <label className="grid gap-2 text-sm">
                Folder name
                <Input
                  autoFocus
                  required
                  value={folder?.name ?? ""}
                  disabled={busy}
                  onChange={(event) => {
                    if (folder)
                      setFolder({
                        ...folder,
                        name: event.target.value,
                        error: undefined,
                      });
                  }}
                />
              </label>
              {folder?.error && (
                <p role="alert" className="text-sm text-destructive">
                  {folder.error}
                </p>
              )}
              <DialogFooter>
                <Button
                  type="button"
                  variant="outline"
                  disabled={busy}
                  onClick={() => setFolder(null)}
                >
                  Cancel
                </Button>
                <Button type="submit" disabled={busy || !folder?.name.trim()}>
                  {busy ? "Creating…" : "Create folder"}
                </Button>
              </DialogFooter>
            </form>
          </DialogContent>
        </Dialog>
        <Dialog
          open={!!error}
          onOpenChange={(open) => {
            if (!open) setError(null);
          }}
        >
          <DialogContent>
            <DialogHeader>
              <DialogTitle>Workspace action couldn’t finish</DialogTitle>
              <DialogDescription>{error}</DialogDescription>
            </DialogHeader>
            <DialogFooter>
              <Button onClick={() => setError(null)}>Close</Button>
            </DialogFooter>
          </DialogContent>
        </Dialog>
        <Dialog
          open={!!review}
          onOpenChange={(open) => {
            if (!open && !busy) setReview(null);
          }}
        >
          <DialogContent>
            <DialogHeader>
              <DialogTitle>
                {review?.conflicts.length
                  ? "Replace existing files?"
                  : "Upload couldn’t finish"}
              </DialogTitle>
              <DialogDescription>
                {review?.conflicts.length
                  ? `${review.conflicts.length} ${review.conflicts.length === 1 ? "file already exists" : "files already exist"}. Replace them, or skip them and upload the remaining items. Nothing has been uploaded yet.`
                  : "Review the error before trying again. Retrying checks the latest workspace contents first."}
              </DialogDescription>
            </DialogHeader>
            {!!review?.conflicts.length && (
              <ul className="max-h-48 overflow-auto break-all text-sm">
                {review.conflicts.map((path) => (
                  <li key={path}>{path}</li>
                ))}
              </ul>
            )}
            {review?.error && (
              <p role="alert" className="text-sm text-destructive">
                {review.error}
              </p>
            )}
            <DialogFooter>
              <Button
                variant="outline"
                disabled={busy}
                onClick={() => setReview(null)}
              >
                {review?.error ? "Close" : "Cancel"}
              </Button>
              {!!review?.conflicts.length && (
                <Button
                  variant="outline"
                  disabled={busy}
                  onClick={() => {
                    const paths = new Set(review.conflicts);
                    const remaining = review.entries.filter(
                      (entry) => !paths.has(entry.path),
                    );
                    setReview(null);
                    if (remaining.length) void upload(async () => remaining);
                  }}
                >
                  Skip existing
                </Button>
              )}
              {!!review?.entries.length && (
                <Button
                  disabled={busy}
                  onClick={() =>
                    void upload(
                      async () => review.entries,
                      review.conflicts.length ? review.revision : undefined,
                    )
                  }
                >
                  {busy
                    ? progress
                    : review.conflicts.length
                      ? "Replace and upload"
                      : "Retry"}
                </Button>
              )}
            </DialogFooter>
          </DialogContent>
        </Dialog>
        <Dialog
          open={!!workspaceRenaming}
          onOpenChange={(open) => {
            if (!open && !busy) setWorkspaceRenaming(null);
          }}
        >
          <DialogContent>
            <form
              className="grid gap-4"
              onSubmit={(event) => {
                event.preventDefault();
                void confirmRenameWorkspace();
              }}
            >
              <DialogHeader>
                <DialogTitle>Rename workspace</DialogTitle>
                <DialogDescription>
                  Choose a new display name. Connected sessions keep using this
                  workspace.
                </DialogDescription>
              </DialogHeader>
              <label className="grid gap-2 text-sm">
                Workspace name
                <Input
                  autoFocus
                  required
                  maxLength={100}
                  disabled={busy}
                  value={workspaceRenaming?.name ?? ""}
                  onFocus={(event) => event.currentTarget.select()}
                  onChange={(event) => {
                    if (workspaceRenaming)
                      setWorkspaceRenaming({
                        ...workspaceRenaming,
                        name: event.target.value,
                        error: undefined,
                      });
                  }}
                />
              </label>
              {workspaceRenaming?.error && (
                <p role="alert" className="text-sm text-destructive">
                  {workspaceRenaming.error}
                </p>
              )}
              <DialogFooter>
                <Button
                  type="button"
                  variant="outline"
                  disabled={busy}
                  onClick={() => setWorkspaceRenaming(null)}
                >
                  Cancel
                </Button>
                <Button
                  type="submit"
                  disabled={
                    busy ||
                    !canConfigureWorkspace ||
                    !workspaceRenaming?.name.trim() ||
                    workspaceRenaming.name.trim() ===
                      workspaceRenaming.originalName
                  }
                >
                  {busy ? "Renaming…" : "Rename"}
                </Button>
              </DialogFooter>
            </form>
          </DialogContent>
        </Dialog>
        <Dialog
          open={!!workspaceDeletion}
          onOpenChange={(open) => {
            if (!open && !busy) setWorkspaceDeletion(null);
          }}
        >
          <DialogContent>
            <DialogHeader>
              <DialogTitle>Delete workspace?</DialogTitle>
              <DialogDescription>
                “{workspaceDeletion?.name}” will be removed from your workspace
                list. Previously stored file versions will be retained.
              </DialogDescription>
            </DialogHeader>
            {workspaceDeletion?.error && (
              <p role="alert" className="text-sm text-destructive">
                {workspaceDeletion.error}
              </p>
            )}
            <DialogFooter>
              <Button
                variant="outline"
                disabled={busy}
                onClick={() => setWorkspaceDeletion(null)}
              >
                Cancel
              </Button>
              <Button
                variant="destructive"
                disabled={busy || !canConfigureWorkspace}
                onClick={() => void confirmDeleteWorkspace()}
              >
                {busy ? "Deleting…" : "Delete workspace"}
              </Button>
            </DialogFooter>
          </DialogContent>
        </Dialog>
        <Dialog
          open={!!deletion}
          onOpenChange={(open) => {
            if (!open && !busy) setDeletion(null);
          }}
        >
          <DialogContent>
            <DialogHeader>
              <DialogTitle>
                Delete {deletion?.directory ? "folder" : "file"}?
              </DialogTitle>
              <DialogDescription>
                {deletion?.directory
                  ? `“${deletion.path}” and all files and folders inside it will be removed from this workspace.`
                  : `“${deletion?.path}” will be removed from this workspace.`}
              </DialogDescription>
            </DialogHeader>
            {deletion?.error && (
              <p role="alert" className="text-sm text-destructive">
                {deletion.error}
              </p>
            )}
            <DialogFooter>
              <Button
                variant="outline"
                disabled={busy}
                onClick={() => setDeletion(null)}
              >
                {deletion?.error ? "Close" : "Cancel"}
              </Button>
              {!deletion?.error && (
                <Button
                  variant="destructive"
                  disabled={busy}
                  onClick={() => void confirmDelete()}
                >
                  {busy
                    ? "Deleting…"
                    : deletion?.directory
                      ? "Delete folder"
                      : "Delete file"}
                </Button>
              )}
            </DialogFooter>
          </DialogContent>
        </Dialog>
        <Dialog
          open={!!bulkDeletion}
          onOpenChange={(open) => {
            if (!open && !busy) setBulkDeletion(null);
          }}
        >
          <DialogContent>
            <DialogHeader>
              <DialogTitle>Delete {itemCount(bulkDeletion?.paths.length ?? 0)}?</DialogTitle>
              <DialogDescription>
                The selected files and folders, with everything inside the
                folders, will be removed from this workspace.
              </DialogDescription>
            </DialogHeader>
            {bulkDeletion?.error && (
              <p role="alert" className="text-sm text-destructive">
                {bulkDeletion.error}
              </p>
            )}
            <DialogFooter>
              <Button
                variant="outline"
                disabled={busy}
                onClick={() => setBulkDeletion(null)}
              >
                {bulkDeletion?.error ? "Close" : "Cancel"}
              </Button>
              {!bulkDeletion?.error && (
                <Button
                  variant="destructive"
                  disabled={busy}
                  onClick={() => void confirmBulkDelete()}
                >
                  {busy ? "Deleting…" : `Delete ${itemCount(bulkDeletion?.paths.length ?? 0)}`}
                </Button>
              )}
            </DialogFooter>
          </DialogContent>
        </Dialog>
        <Dialog
          open={!!bulkMove}
          onOpenChange={(open) => {
            if (!open && !busy) setBulkMove(null);
          }}
        >
          <DialogContent>
            <form
              className="grid gap-4"
              onSubmit={(event) => {
                event.preventDefault();
                void confirmBulkMove();
              }}
            >
              <DialogHeader>
                <DialogTitle>Move {itemCount(bulkMove?.paths.length ?? 0)}</DialogTitle>
                <DialogDescription>
                  Choose the folder to move them into. They keep their names.
                </DialogDescription>
              </DialogHeader>
              {bulkMove && (
                <FolderPicker
                  entries={bulkMove.snapshot.manifest.root.entries}
                  moving={bulkMove.paths}
                  value={bulkMove.parent}
                  disabled={busy}
                  onChange={(parent) => setBulkMove({ ...bulkMove, parent, error: undefined })}
                />
              )}
              {bulkMove?.error && (
                <p role="alert" className="text-sm text-destructive">
                  {bulkMove.error}
                </p>
              )}
              <DialogFooter>
                <Button
                  type="button"
                  variant="outline"
                  disabled={busy}
                  onClick={() => setBulkMove(null)}
                >
                  Cancel
                </Button>
                <Button
                  type="submit"
                  disabled={
                    busy ||
                    bulkMove?.parent == null ||
                    bulkMove.paths.every((path) => workspaceParentPath(path) === bulkMove.parent)
                  }
                >
                  {busy ? "Moving…" : "Move"}
                </Button>
              </DialogFooter>
            </form>
          </DialogContent>
        </Dialog>
      </div>
    </Transfers.Provider>
  );
}

const itemCount = (count: number) => `${count} ${count === 1 ? "item" : "items"}`;

/// Why nothing is written at a path a template, or the universe document,
/// manages.

/// The entry at a path of a tree, if there is one.
function entryAt(entries: Record<string, VfsTreeEntry>, path: string): VfsTreeEntry | undefined {
  let holder: Record<string, VfsTreeEntry> | undefined = entries;
  let entry: VfsTreeEntry | undefined;
  for (const part of path.split("/")) {
    entry = holder && Object.hasOwn(holder, part) ? holder[part] : undefined;
    if (!entry) return undefined;
    holder = entry.kind === "directory" ? entry.entries : undefined;
  }
  return entry;
}

/// Every folder of a tree, each after its parent, by name: the places a
/// move can go, the workspace root ("") first.
function workspaceFolders(
  entries: Record<string, VfsTreeEntry>,
  parent = "",
  depth = 1,
): Array<{ path: string; name: string; depth: number }> {
  return Object.keys(entries)
    .filter((name) => entries[name]!.kind === "directory")
    .sort((a, b) => a.localeCompare(b))
    .flatMap((name) => {
      const path = parent ? `${parent}/${name}` : name;
      const entry = entries[name] as VfsDirEntry;
      return [{ path, name, depth }, ...workspaceFolders(entry.entries, path, depth + 1)];
    });
}

/// Picks the folder a move goes to: the workspace's folders as an indented
/// list of choices. A moving folder and every folder inside one cannot be
/// picked.
function FolderPicker({
  entries,
  moving,
  value,
  disabled,
  onChange,
}: {
  entries: Record<string, VfsTreeEntry>;
  moving: readonly string[];
  value: string | null;
  disabled: boolean;
  onChange: (parent: string) => void;
}) {
  const folders = useMemo(
    () => [{ path: "", name: "Workspace root", depth: 0 }, ...workspaceFolders(entries)],
    [entries],
  );
  return (
    <div
      role="radiogroup"
      aria-label="Destination folder"
      className="max-h-72 overflow-y-auto rounded-md border py-1"
    >
      {folders.map((folder) => {
        const blocked = moving.some(
          (path) => folder.path === path || folder.path.startsWith(`${path}/`),
        );
        const checked = value === folder.path;
        return (
          <label
            key={folder.path}
            title={`/${folder.path}`}
            className={cn(
              "flex min-w-0 items-center gap-2 py-1 pr-3 text-sm",
              blocked || disabled ? "opacity-50" : "cursor-action hover:bg-muted/50",
              checked && "bg-muted",
            )}
            style={{ paddingLeft: `${0.75 + folder.depth}rem` }}
          >
            <input
              type="radio"
              name="workspace-move-destination"
              className="accent-primary"
              aria-label={folder.path ? `/${folder.path}` : "Workspace root /"}
              checked={checked}
              disabled={blocked || disabled}
              onChange={() => onChange(folder.path)}
            />
            <FolderClosedIcon aria-hidden className="size-4 shrink-0 text-muted-foreground" />
            <span className="truncate">{folder.name}</span>
          </label>
        );
      })}
    </div>
  );
}

/// The files list's selection mode, inside a workspace's transfers; null
/// outside one.
export function useWorkspaceSelection(): WorkspaceSelection | null {
  return useContext(Transfers)?.selection ?? null;
}

/// While selecting: how many entries are ticked, what can be done with
/// them, and the way out (Cancel, or Escape).
export function WorkspaceSelectionBar() {
  const selection = useWorkspaceSelection();
  if (!selection?.selecting) return null;
  return (
    <div
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.preventDefault();
          selection.exit();
        }
      }}
    >
      <ListPaneToolbar className="bg-muted/40">
        <Checkbox
          // In the rows' checkbox column.
          className={LIST_CHECKBOX_INSET_CLASS}
          checked={selection.allSelected}
          onCheckedChange={(checked) => selection.selectAll(checked === true)}
          aria-label="Select all files and folders"
        />
        <span className="text-muted-foreground" role="status">
          {selection.count} selected
        </span>
        <ListSelectionButtons actions={selection.actions} />
        <Button variant="ghost" size="sm" onClick={selection.exit}>
          Cancel
        </Button>
      </ListPaneToolbar>
    </div>
  );
}

/// Whether an entry can be dragged now, and its drag start. Nothing in a
/// managed workspace is dragged.
export function useWorkspaceEntryDrag() {
  const transfers = useContext(Transfers);
  return {
    draggable: (_path: string) => transfers?.canDrag ?? false,
    onDragStart: (event: DragEvent, path: string) =>
      transfers?.startDrag(event, path),
  };
}

/// The template or universe document that owns the open workspace, with
/// its contents: nothing is written in a managed workspace. Nothing is owned
/// outside a workspace.
export function useWorkspaceLock(): { owner: WorkspaceOwner | undefined; readOnly: boolean } {
  const owner = useContext(Transfers)?.owner;
  return { owner, readOnly: owner?.contents === "managed" };
}

/// Downloads an entry of the open workspace (a folder as a ZIP); null
/// outside a workspace.
export function useWorkspaceDownload() {
  const transfers = useContext(Transfers);
  return transfers ? { download: transfers.download, downloading: transfers.downloading } : null;
}

export function useWorkspaceDropTarget() {
  return useContext(Transfers)?.dragTarget ?? null;
}

export function WorkspaceDropArea({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  const active = useWorkspaceDropTarget() === "";
  return (
    <div
      data-workspace-root
      data-workspace-drop-target={active || undefined}
      className={cn(
        className,
        active && "bg-primary/5 ring-2 ring-inset ring-primary/60",
      )}
    >
      {children}
    </div>
  );
}

export function WorkspaceActionsMenu({
  path = "",
  kind,
  disabled = false,
  tabIndex,
  fileCount,
}: {
  path?: string;
  kind: "workspace" | "folder" | "file";
  disabled?: boolean;
  tabIndex?: number;
  fileCount?: number;
}) {
  const transfers = useContext(Transfers);
  // Ghost and muted on its own; the group's look in a header's tool group.
  const grouped = useInButtonGroup();
  if (!transfers) return null;
  const label =
    kind === "workspace"
      ? "Workspace actions"
      : `${kind === "folder" ? "Folder" : "File"} actions: ${path}`;
  return (
    <DropdownMenu>
      <WithTooltip content={label}>
      <DropdownMenuTrigger
        render={
          <Button
            variant={grouped ? undefined : "ghost"}
            size="icon-sm"
            aria-label={label}
            data-workspace-actions
            tabIndex={tabIndex}
            // A file's or folder's sits in its list row's actions, which place
            // and show it.
            className={cn("shrink-0", !grouped && "text-muted-foreground")}
          />
        }
      >
        {kind === "workspace" ? (
          <>
            {transfers.activity ? (
              <>
                <LoadingIcon className="animate-spin" />
                <span className="sr-only" role="status">
                  {transfers.activity}
                </span>
              </>
            ) : (
              <EditFilesIcon />
            )}
          </>
        ) : (
          <MoreIcon />
        )}
      </DropdownMenuTrigger>
      </WithTooltip>
      <DropdownMenuContent notch align="end" className="w-56">
        <WorkspaceActionsItems path={path} kind={kind} disabled={disabled} fileCount={fileCount} />
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/// What can be done to the workspace, a folder or a file: the items of its
/// menu, whether a dropdown or a context menu shows them.
function WorkspaceActionsItems({
  path,
  kind,
  disabled,
  fileCount,
}: {
  path: string;
  kind: "workspace" | "folder" | "file";
  disabled: boolean;
  fileCount?: number;
}) {
  const transfers = useContext(Transfers);
  if (!transfers) return null;
  const directory = kind !== "file";
  // An owned workspace is not renamed or deleted; a managed one offers no
  // writes at all, as `canUpload` is off.
  const owner = transfers.owner;
  return (
    <>
    {transfers.canUpload && (
      <>
        {directory && (
          <DropdownMenuItem
            disabled={transfers.busy || disabled}
            onClick={() => transfers.newFile(path)}
          >
            <NewFileIcon />
            New file
          </DropdownMenuItem>
        )}
        {directory && (
          <DropdownMenuItem
            disabled={transfers.busy || disabled}
            onClick={() => transfers.newFolder(path)}
          >
            <NewFolderIcon />
            New folder
          </DropdownMenuItem>
        )}
        <DropdownMenuItem
          disabled={transfers.busy || disabled}
          onClick={() => transfers.choose(false, path, !directory)}
        >
          <UploadIcon />
          {directory ? "Upload files" : "Upload replacement…"}
        </DropdownMenuItem>
        {directory && (
          <DropdownMenuItem
            disabled={transfers.busy || disabled}
            onClick={() => transfers.choose(true, path)}
          >
            <UploadFolderIcon />
            Upload folder
          </DropdownMenuItem>
        )}
        {kind === "workspace" && !transfers.selection.selecting && (
          <DropdownMenuItem
            disabled={transfers.busy || disabled}
            onClick={transfers.selection.start}
          >
            <SelectModeIcon />
            Select files and folders
          </DropdownMenuItem>
        )}
      </>
    )}
    <DropdownMenuItem
      disabled={transfers.downloading}
      onClick={() => transfers.download(path, directory)}
    >
      <DownloadIcon />
      {directory ? "Download as ZIP" : "Download"}
    </DropdownMenuItem>
    {path && transfers.canUpload && (
      <>
        <DropdownMenuSeparator />
        <DropdownMenuItem
          disabled={transfers.busy || disabled}
          onClick={() => transfers.rename(path, directory)}
        >
          <EditIcon />
          Rename…
        </DropdownMenuItem>
        <DropdownMenuItem
          variant="destructive"
          disabled={transfers.busy || disabled}
          onClick={() => transfers.remove(path, directory)}
        >
          <DeleteIcon />
          {directory ? "Delete folder…" : "Delete file…"}
        </DropdownMenuItem>
      </>
    )}
    {kind === "workspace" && transfers.canConfigureWorkspace && (
      <>
        <DropdownMenuSeparator />
        <DropdownMenuItem
          disabled={transfers.busy || disabled || owner !== undefined}
          onClick={transfers.renameWorkspace}
        >
          <EditIcon />
          Rename workspace…
        </DropdownMenuItem>
        <DropdownMenuItem
          variant="destructive"
          disabled={transfers.busy || disabled || owner !== undefined}
          onClick={transfers.removeWorkspace}
        >
          <DeleteIcon />
          Delete workspace…
        </DropdownMenuItem>
      </>
    )}
    {owner && (
      <p className="px-2 py-1.5 text-xs text-muted-foreground">
        {workspaceOwnerLabel(owner)}
      </p>
    )}
    {kind === "workspace" && fileCount !== undefined && (
      <>
        <DropdownMenuSeparator />
        <dl
          aria-label="Workspace information"
          className="px-2 py-1.5 text-xs text-muted-foreground"
        >
          <div className="flex items-center justify-between gap-4">
            <dt>Files</dt>
            <dd>{fileCount.toLocaleString()}</dd>
          </div>
        </dl>
      </>
    )}
    </>
  );
}

/// The workspace's actions as a context menu: right-click (or a long press)
/// in `children` opens the actions of `target` (what was clicked, which the
/// caller tracks) at the pointer. `returnFocus` gets the focus back when it
/// closes. Without the workspace's transfers it is just `children`.
export function WorkspaceContextMenu({
  target,
  onOpenChange,
  returnFocus,
  disabled = false,
  className,
  children,
}: {
  target: { path: string; kind: "workspace" | "folder" | "file" };
  onOpenChange?: (open: boolean) => void;
  returnFocus?: RefObject<HTMLElement | null>;
  /** Off (e.g. while selecting, when a selected row's right-click offers the selection's actions). */
  disabled?: boolean;
  className?: string;
  children: ReactNode;
}) {
  const transfers = useContext(Transfers);
  if (!transfers) return <>{children}</>;
  return (
    <ContextMenu disabled={disabled} onOpenChange={(open) => onOpenChange?.(open)}>
      <ContextMenuTrigger className={className}>{children}</ContextMenuTrigger>
      <ContextMenuContent className="w-56" finalFocus={returnFocus}>
        <WorkspaceActionsItems path={target.path} kind={target.kind} disabled={false} />
      </ContextMenuContent>
    </ContextMenu>
  );
}
