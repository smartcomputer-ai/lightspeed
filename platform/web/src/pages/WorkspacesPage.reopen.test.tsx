// @vitest-environment jsdom
import { mockBlobPreviewFetch } from "@/test/blob-preview-fetch";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { lastWorkspaceFile, rememberWorkspaceFile } from "@/lib/last-opened";
import { SETTINGS, settings } from "@/lib/settings";
import { RECENT_WORKSPACE_FILES } from "@/lib/settings/registry";
import { waitForUi } from "@/test/wait-for-ui";
import { WorkspacesPage } from "./WorkspacesPage";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...(await original<typeof import("@/api")>()), api: mocks.api }));
vi.mock("@/lib/permissions", () => ({ useActionPermissions: () => ({ can: (action: string) => action === "read" }) }));
vi.mock("@/lib/universes", () => ({ useActiveUniverse: () => ({ universe: { id: "u" }, handle: "test", isLoading: false }) }));

let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
let location = "";
const blobRef = `sha256:${"a".repeat(64)}`;
const workspace = (workspaceId: string) => ({ workspaceId, displayName: workspaceId, revision: 1, files: 1 });
const tree = (workspaceId: string) => ({
  workspace: workspace(workspaceId),
  manifest: {
    root: { entries: { docs: { kind: "directory", entries: {
      "notes.txt": { kind: "file", blob_ref: blobRef, size_bytes: 1, executable: false, media_type: "text/plain" },
    } } } },
    totals: { files: 1, bytes: 1 },
  },
});

beforeEach(() => {
  mockBlobPreviewFetch((path) => mocks.api("GET", path));
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  notifyManager.setNotifyFunction((notify) => act(notify));
  localStorage.clear();
  mocks.api.mockReset().mockImplementation(async (_method: string, path: string) => {
    if (path.endsWith("/workspaces")) return [workspace("first"), workspace("second")];
    const tree_ = /\/workspaces\/([^/]+)\/tree$/.exec(path);
    if (tree_) return tree(tree_[1]!);
    if (path.endsWith("/content")) return { bytesBase64: btoa("x") };
    throw new Error(`Unexpected request: ${path}`);
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  notifyManager.setNotifyFunction((notify) => notify());
  container.remove();
  vi.unstubAllGlobals();
});

function Location() {
  const current = useLocation();
  location = current.pathname;
  return null;
}

async function show(path: string) {
  await act(async () => root.render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[path]}>
        <Location />
        <Routes>
          <Route path="/u/:handle/workspaces" element={<WorkspacesPage />} />
          <Route path="/u/:handle/workspaces/:workspaceId" element={<WorkspacesPage />} />
          <Route path="/u/:handle/workspaces/:workspaceId/files/*" element={<WorkspacesPage />} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  ));
}

it("opens the first workspace when none is remembered", async () => {
  await show("/u/test/workspaces");
  await waitForUi(() => expect(location).toBe("/u/test/workspaces/first"));
});

it("reopens the last workspace on the file open last in it", async () => {
  await settings.set(SETTINGS.lastWorkspace("u"), "second");
  rememberWorkspaceFile("u", "second", "docs/notes.txt");
  await show("/u/test/workspaces");
  await waitForUi(() => expect(location).toBe("/u/test/workspaces/second/files/docs/notes.txt"));
  await waitForUi(() => expect(container.textContent).toContain("docs/notes.txt"));
});

it("remembers the workspace and file that are open", async () => {
  await show("/u/test/workspaces/second/files/docs/notes.txt");
  await waitForUi(() => expect(lastWorkspaceFile("u", "second")).toBe("docs/notes.txt"));
  expect(settings.get(SETTINGS.lastWorkspace("u"))).toBe("second");
});

it("lands on the workspace's file list on a phone", async () => {
  vi.stubGlobal("innerWidth", 500);
  await settings.set(SETTINGS.lastWorkspace("u"), "second");
  rememberWorkspaceFile("u", "second", "docs/notes.txt");
  await show("/u/test/workspaces");
  await waitForUi(() => expect(location).toBe("/u/test/workspaces/second"));
  await act(async () => { await new Promise((resolve) => setTimeout(resolve, 20)); });
  expect(location).toBe("/u/test/workspaces/second");
});

it("falls back to the first workspace when the remembered one is gone", async () => {
  await settings.set(SETTINGS.lastWorkspace("u"), "deleted");
  await show("/u/test/workspaces");
  await waitForUi(() => expect(location).toBe("/u/test/workspaces/first"));
});

it("forgets a remembered file that is gone and shows the workspace", async () => {
  rememberWorkspaceFile("u", "first", "docs/removed.txt");
  await show("/u/test/workspaces/first");
  await waitForUi(() => expect(location).toBe("/u/test/workspaces/first"));
  await waitForUi(() => expect(lastWorkspaceFile("u", "first")).toBeNull());
  expect(container.textContent).not.toContain("File not found");
});

it("still says so when a file never opened here is not found", async () => {
  await show("/u/test/workspaces/first/files/docs/missing.txt");
  await waitForUi(() => expect(container.textContent).toContain("File not found in this workspace."));
  expect(location).toBe("/u/test/workspaces/first/files/docs/missing.txt");
});

it("keeps the file of only the most recent workspaces", () => {
  for (let i = 0; i <= RECENT_WORKSPACE_FILES; i++) rememberWorkspaceFile("u", `w${i}`, "a.txt");
  expect(settings.get(SETTINGS.lastWorkspaceFiles("u"))).toHaveLength(RECENT_WORKSPACE_FILES);
  expect(lastWorkspaceFile("u", "w0")).toBeNull();
  expect(lastWorkspaceFile("u", `w${RECENT_WORKSPACE_FILES}`)).toBe("a.txt");
});
