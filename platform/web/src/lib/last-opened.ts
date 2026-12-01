import { SETTINGS, settings, type Setting } from "@/lib/settings";
import { OPEN_WORKSPACE_FOLDERS, RECENT_WORKSPACE_FILES } from "@/lib/settings/registry";

/// Whether a list opened bare reopens the item open last. Phones show the
/// list first: list and detail share the screen only from the `md`
/// breakpoint (768px, the one `useIsMobile` uses). Read at once, not from
/// `useIsMobile`, whose first render always reports a wide screen.
export function reopensLastOpened(): boolean {
  return window.innerWidth >= 768;
}

/// Remembers the item open now.
export function rememberOpened(setting: Setting<string | null>, id: string) {
  if (settings.get(setting) === id) return;
  settings.set(setting, id).catch(() => {
    // The list opens bare instead.
  });
}

/// Forgets an item that is gone, unless something else was opened since.
export function forgetOpened(setting: Setting<string | null>, id: string) {
  if (settings.get(setting) !== id) return;
  settings.set(setting, null).catch(() => {
    // A stale item is dropped again when it is next found missing.
  });
}

/// The file open last in a workspace, if any.
export function lastWorkspaceFile(universeId: string, workspaceId: string): string | null {
  return settings.get(SETTINGS.lastWorkspaceFiles(universeId)).find((entry) => entry.workspaceId === workspaceId)?.path ?? null;
}

/// Remembers the file open in a workspace, which becomes the most recent;
/// the least recent workspace beyond the limit is forgotten.
export function rememberWorkspaceFile(universeId: string, workspaceId: string, path: string) {
  const setting = SETTINGS.lastWorkspaceFiles(universeId);
  const files = settings.get(setting);
  if (files[0]?.workspaceId === workspaceId && files[0].path === path) return;
  const next = [{ workspaceId, path }, ...files.filter((entry) => entry.workspaceId !== workspaceId)];
  settings.set(setting, next.slice(0, RECENT_WORKSPACE_FILES)).catch(() => {
    // The workspace opens on its file list instead.
  });
}

/// Forgets a workspace's file that is gone, unless another was opened since.
export function forgetWorkspaceFile(universeId: string, workspaceId: string, path: string) {
  const setting = SETTINGS.lastWorkspaceFiles(universeId);
  const files = settings.get(setting);
  if (!files.some((entry) => entry.workspaceId === workspaceId && entry.path === path)) return;
  settings.set(setting, files.filter((entry) => entry.workspaceId !== workspaceId)).catch(() => {
    // A stale file is dropped again when it is next found missing.
  });
}

/// The folders left open in a workspace's file tree.
export function openWorkspaceFolders(universeId: string, workspaceId: string): readonly string[] {
  return settings.get(SETTINGS.workspaceOpenFolders(universeId)).find((entry) => entry.workspaceId === workspaceId)?.paths ?? [];
}

/// Remembers the folders open in a workspace's file tree, which becomes the
/// most recent; the least recent workspace beyond the limit is forgotten.
export function rememberWorkspaceFolders(universeId: string, workspaceId: string, paths: readonly string[]) {
  const setting = SETTINGS.workspaceOpenFolders(universeId);
  const all = settings.get(setting);
  const kept = [...paths].sort().slice(0, OPEN_WORKSPACE_FOLDERS);
  const current = all.find((entry) => entry.workspaceId === workspaceId);
  if (!current && !kept.length) return;
  if (all[0] === current && current && current.paths.length === kept.length && current.paths.every((path, index) => path === kept[index])) return;
  const others = all.filter((entry) => entry.workspaceId !== workspaceId);
  const next = kept.length ? [{ workspaceId, paths: kept }, ...others] : others;
  settings.set(setting, next.slice(0, RECENT_WORKSPACE_FILES)).catch(() => {
    // The tree reopens with its folders closed instead.
  });
}
