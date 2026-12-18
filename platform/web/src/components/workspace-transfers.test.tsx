// @vitest-environment jsdom
import { mockBlobPreviewFetch } from "@/test/blob-preview-fetch";
import { act, type ReactNode, type ReactElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { WorkspacesPage } from "@/pages/WorkspacesPage";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ApiError, type VfsTreeEntry } from "@/api";
import {
  WorkspaceTransfers,
  WorkspaceActionsMenu,
  WorkspaceDropArea,
  WorkspaceSelectionBar,
} from "./workspace-transfers";
import { WorkspaceFileTree } from "./workspace-file-tree";
import { waitForUi } from "@/test/wait-for-ui";
import { stageWorkspaceFiles } from "@/lib/workspace-transfers";

vi.mock("@/lib/workspace-transfers", async (original) => ({
  ...(await original<typeof import("@/lib/workspace-transfers")>()),
  stageWorkspaceFiles: vi.fn<typeof stageWorkspaceFiles>(async (_universe, entries) => entries.map(entry =>
    entry.kind === "directory" ? entry : { kind: "file", path: entry.path, sizeBytes: entry.file.size,
      blobRef: "sha256:" + "a".repeat(64), ...(entry.file.type ? { mediaType: entry.file.type } : {}) })),
}));
const mocks = vi.hoisted(() => ({
  api: vi.fn(),
  editable: true,
  configurable: true,
  workspaceRemoved: vi.fn(),
  removed: vi.fn(),
  renamed: vi.fn(),
  newFile: vi.fn(),
}));
vi.mock("@/api", async (original) => ({
  ...(await original<typeof import("@/api")>()),
  api: mocks.api,
}));
vi.mock("@/lib/permissions", () => ({
  useActionPermissions: () => ({
    can: (action: string) =>
      mocks.editable && (action !== "configureResource" || mocks.configurable),
  }),
}));
vi.mock("@/lib/universes", () => ({
  useActiveUniverse: () => ({
    universe: { id: "u" },
    handle: "test",
    isLoading: false,
  }),
}));
// Exercise our menu actions without Floating UI's popup geometry in jsdom.
vi.mock("@/components/ui/dropdown-menu", async () => {
  const { createContext, useContext, useState, cloneElement } =
    await import("react");
  const Menu = createContext({ open: false, setOpen: (_open: boolean) => {} });
  return {
    DropdownMenu: ({ children }: { children: ReactNode }) => {
      const [open, setOpen] = useState(false);
      return (
        <Menu.Provider value={{ open, setOpen }}>{children}</Menu.Provider>
      );
    },
    DropdownMenuTrigger: ({
      render,
      children,
    }: {
      render: ReactElement;
      children: ReactNode;
    }) => {
      const { open, setOpen } = useContext(Menu);
      return cloneElement(
        render as ReactElement<{ onClick: () => void }>,
        { onClick: () => setOpen(!open) },
        children,
      );
    },
    DropdownMenuContent: ({ children }: { children: ReactNode }) =>
      useContext(Menu).open ? <div role="menu">{children}</div> : null,
    DropdownMenuItem: ({
      children,
      onClick,
      disabled,
    }: {
      children: ReactNode;
      onClick: () => void;
      disabled?: boolean;
    }) => {
      const { setOpen } = useContext(Menu);
      return (
        <button
          role="menuitem"
          disabled={disabled}
          onClick={() => {
            setOpen(false);
            onClick();
          }}
        >
          {children}
        </button>
      );
    },
    DropdownMenuSeparator: () => <hr />,
    // The detail header's collapsed ⋯ menu: groups of view choices.
    DropdownMenuGroup: ({ children }: { children: ReactNode }) => <div role="group">{children}</div>,
    DropdownMenuLabel: ({ children }: { children: ReactNode }) => <div>{children}</div>,
    DropdownMenuRadioGroup: ({ children }: { children: ReactNode }) => <div>{children}</div>,
    DropdownMenuRadioItem: ({ children }: { children: ReactNode }) => (
      <button role="menuitemradio">{children}</button>
    ),
  };
});
let root: Root;
let container: HTMLDivElement;
let entries: Record<string, VfsTreeEntry>;
let transferClient: QueryClient;
const clients: QueryClient[] = [];
function createQueryClient() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  clients.push(client);
  return client;
}
const originalPdfSupport = Object.getOwnPropertyDescriptor(
  navigator,
  "pdfViewerEnabled",
);
const file: VfsTreeEntry = {
  kind: "file",
  blob_ref: "old",
  size_bytes: 1,
  executable: false,
};
const tree = (revision = 3) => ({
  workspace: { revision },
  manifest: { root: { entries }, totals: { files: 1, bytes: 1 } },
});
beforeEach(() => {
  localStorage.clear();
  mockBlobPreviewFetch(path => mocks.api("GET", path));
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  notifyManager.setNotifyFunction((notify) => act(notify));
  transferClient = createQueryClient();
  mocks.editable = true;
  mocks.configurable = true;
  mocks.workspaceRemoved.mockReset();
  mocks.removed.mockReset();
  mocks.renamed.mockReset();
  mocks.newFile.mockReset();
  entries = { docs: { kind: "directory", entries: { "a #?.txt": file } } };
  mocks.api.mockReset().mockImplementation(async () => tree());
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  clients.splice(0).forEach((client) => client.clear());
  notifyManager.setNotifyFunction((notify) => notify());
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  if (originalPdfSupport)
    Object.defineProperty(navigator, "pdfViewerEnabled", originalPdfSupport);
  else Reflect.deleteProperty(navigator, "pdfViewerEnabled");
});
async function waitForEditor() {
  return waitForUi(() => {
    const editor = container.querySelector('textarea[aria-label="File contents"]');
    expect(editor).toBeInstanceOf(HTMLTextAreaElement);
    return editor as HTMLTextAreaElement;
  });
}
async function render(withTree = false) {
  const client = transferClient;
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <WorkspaceTransfers
          universeId="u"
          workspaceId="ws"
          onRemoved={mocks.removed}
          onRenamed={mocks.renamed}
          onNewFile={mocks.newFile}
          onWorkspaceRemoved={mocks.workspaceRemoved}
        >
          <WorkspaceActionsMenu kind="workspace" />
          {withTree ? (
            <MemoryRouter>
              <WorkspaceDropArea>
                <WorkspaceFileTree
                  entries={entries}
                  universeId="universe"
                  handle="test"
                  workspaceId="ws"
                  activePath={undefined}
                />
              </WorkspaceDropArea>
            </MemoryRouter>
          ) : (
            <>
              <div className="group/tree-row" data-workspace-folder="docs">
                <WorkspaceActionsMenu path="docs" kind="folder" />
              </div>
              <WorkspaceActionsMenu path="docs/a #?.txt" kind="file" />
            </>
          )}
        </WorkspaceTransfers>
      </QueryClientProvider>,
    ),
  );
  await waitForUi(() => expect(client.getQueryState(["workspace-tree", "u", "ws"])?.status).toBe("success"));
  // Folders start collapsed; these tests drag into and out of nested ones.
  if (withTree) await expandAllFolders();
}
async function expandAllFolders() {
  for (;;) {
    const collapsed = container.querySelector<HTMLElement>(
      '[role="treeitem"][aria-expanded="false"] [data-tree-entry]',
    );
    if (!collapsed) return;
    await act(async () => collapsed.click());
  }
}
async function click(element: Element | null | undefined) {
  if (!element) throw new Error("Expected a clickable element");
  await act(async () => {
    (element as HTMLElement).click();
  });
}
/// A button by its visible label (a save button lays out every state's
/// label but shows one).
const button = (text: string) =>
  Array.from(document.querySelectorAll("button")).find(
    (button) => (button.querySelector("[data-save-label]:not([aria-hidden])") ?? button).textContent === text,
  );
const item = (text: string) =>
  Array.from(document.querySelectorAll('[role="menuitem"]')).find(
    (item) => item.textContent === text,
  );
async function menu(label: string) {
  await click(container.querySelector(`[aria-label="${label}"]`));
}
/// Right-clicks a file or folder in the tree: its actions' context menu.
async function contextMenu(path: string) {
  const row = container.querySelector(`[role="treeitem"][data-tree-path="${path}"] [data-tree-entry]`);
  if (!row) throw new Error(`No tree row for ${path}`);
  await act(async () => {
    row.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2, clientX: 10, clientY: 10 }));
  });
}
async function select(files: File[], replacement = false) {
  const input = container.querySelector(
    `[aria-label="${replacement ? "Select replacement file" : "Select files to upload"}"]`,
  )!;
  Object.defineProperty(input, "files", { configurable: true, value: files });
  await act(async () => {
    input.dispatchEvent(new Event("change", { bubbles: true }));
  });
}
const writes = () =>
  mocks.api.mock.calls.filter(([method]) => method === "POST");

it("keeps one transfer bar across reads, retries, reused bytes and file boundaries", async () => {
  const started = deferred<Parameters<typeof stageWorkspaceFiles>[3]>();
  const staged = deferred<Awaited<ReturnType<typeof stageWorkspaceFiles>>>();
  const published = deferred<unknown>();
  vi.mocked(stageWorkspaceFiles).mockImplementationOnce(async (_id, _entries, _signal, report) => {
    started.resolve(report);
    return staged.promise;
  });
  mocks.api.mockImplementation(async method => method === "POST" ? published.promise : tree());
  await render();
  const files = [new File(["abcd"], "first.dmg"), new File(["efgh"], "second.dmg")];
  await select(files);
  const report = await started.promise;
  const panel = await waitForUi(() => {
    const panel = container.querySelector('[aria-label="Workspace upload"]');
    expect(panel).not.toBeNull();
    return panel!;
  });
  const update = async (index: number, phase: "hashing" | "uploading" | "composing", bytes: number, expected: number) => {
    await act(() => report({
      kind: "progress", index, path: files[index - 1]!.name, phase, bytes, completedBytes: (index - 1) * 4,
    }));
    const bar = panel.querySelector("progress")!;
    expect([bar.value, bar.max]).toEqual([expected, 8]);
    expect(panel.textContent).toContain(`File ${index} of 2`);
    expect(panel.textContent).toContain(`${expected} bytes of 8 bytes`);
  };
  await update(1, "hashing", 4, 0);
  await update(1, "uploading", 3, 3);
  await update(1, "uploading", 0, 3); // The server asked for this part again.
  await update(1, "composing", 4, 4);
  await update(2, "hashing", 4, 4);
  await update(2, "composing", 4, 8); // The second file already exists in storage.
  expect(panel.querySelector('[role="status"]')?.textContent).toBe("Assembling file");
  expect(panel.textContent).not.toContain("·");
  await act(() => staged.resolve([]));
  expect(panel.textContent).toContain("Publishing workspace");
  expect(panel.querySelector("progress")).toBeNull();
  await act(() => published.resolve(tree()));
  expect(container.contains(panel)).toBe(false);
});

async function drag(type: string, target: Element, types = ["Files"]) {
  const event = new Event(type, { bubbles: true, cancelable: true });
  const transfer = {
    types,
    dropEffect: "none",
    items: [{ kind: "file", getAsFile: () => new File(["hello"], "new.txt") }],
  };
  Object.defineProperty(event, "dataTransfer", { value: transfer });
  await act(async () => {
    target.dispatchEvent(event);
  });
  return transfer;
}

it("highlights the exact drop destination and uploads to the folder shown", async () => {
  entries = {
    docs: {
      kind: "directory",
      entries: {
        nested: { kind: "directory", entries: { "existing.txt": file } },
      },
    },
  };
  await render(true);
  const rootArea = container.querySelector("[data-workspace-root]")!;
  const folderRow = (path: string) =>
    container.querySelector(`[data-tree-path="${path}"] > [data-tree-entry]`)!;
  const highlighted = () =>
    container.querySelectorAll('[data-workspace-drop-target="true"]');
  await drag("dragenter", rootArea);
  expect([...highlighted()]).toEqual([rootArea]);
  expect(container.querySelector('[role="status"]')?.textContent).toContain(
    "workspace root /",
  );
  await drag("dragover", folderRow("docs").querySelector("span")!);
  expect([...highlighted()]).toEqual([folderRow("docs")]);
  expect(container.querySelector('[role="status"]')?.textContent).toContain(
    "/docs",
  );
  const nested = folderRow("docs/nested");
  await drag("dragover", nested.querySelector("span")!);
  expect([...highlighted()]).toEqual([nested]);
  expect(container.querySelector('[role="status"]')?.textContent).toContain(
    "/docs/nested",
  );
  // Files inside a folder target that folder, not the file itself.
  const fileLink = container.querySelector(
    '[data-tree-path="docs/nested/existing.txt"] a',
  )!;
  expect((await drag("dragover", fileLink)).dropEffect).toBe("copy");
  expect([...highlighted()]).toEqual([nested]);
  await drag("drop", fileLink);
  await waitForWrites();
  expect(writes()[0]?.[2].entries[0].path).toBe("docs/nested/new.txt");
  expect(highlighted()).toHaveLength(0);
  expect(container.querySelector('[role="status"]')?.textContent).toBe("Uploaded 1 file to /docs/nested");
});

it("switches back to the root destination and clears the hint when dragging leaves or ends", async () => {
  await render(true);
  const rootArea = container.querySelector("[data-workspace-root]")!;
  const row = container.querySelector('[data-tree-path="docs"] > [data-tree-entry]')!;
  await drag("dragenter", row);
  await drag("dragover", rootArea);
  expect(rootArea.getAttribute("data-workspace-drop-target")).toBe("true");
  expect(row.hasAttribute("data-workspace-drop-target")).toBe(false);
  expect(container.querySelector('[role="status"]')?.textContent).toContain(
    "workspace root /",
  );
  await drag("dragleave", rootArea);
  expect(container.querySelector('[role="status"]')).toBeNull();
  expect(
    container.querySelector('[data-workspace-drop-target="true"]'),
  ).toBeNull();
  await drag("dragenter", row);
  await drag("dragend", row);
  expect(container.querySelector('[role="status"]')).toBeNull();
});

it("does not advertise a drop destination for viewers or text drags", async () => {
  await render(true);
  const rootArea = container.querySelector("[data-workspace-root]")!;
  await drag("dragenter", rootArea, ["text/plain"]);
  expect(container.querySelector('[role="status"]')).toBeNull();
  mocks.editable = false;
  await render(true);
  await drag("dragenter", rootArea);
  expect((await drag("dragover", rootArea)).dropEffect).toBe("none");
  expect(container.querySelector('[role="status"]')).toBeNull();
  expect(
    container.querySelector('[data-workspace-drop-target="true"]'),
  ).toBeNull();
});
async function waitForWrites(count = 1) {
  await waitForUi(() => expect(writes()).toHaveLength(count));
}

async function folderName(name: string) {
  await waitForUi(() => expect(document.querySelector('[role="dialog"] input')).not.toBeNull());
  const input = document.querySelector<HTMLInputElement>(
    '[role="dialog"] input',
  )!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(
      HTMLInputElement.prototype,
      "value",
    )!.set!.call(input, name);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

it("requires confirmation to delete a workspace and allows cancellation", async () => {
  await render();
  await menu("Workspace actions");
  await click(item("Delete workspace…"));
  expect(document.querySelector('[role="dialog"]')?.textContent).toContain(
    "Previously stored file versions will be retained",
  );
  expect(mocks.api.mock.calls.some(([method]) => method === "DELETE")).toBe(
    false,
  );
  await click(button("Cancel"));
  expect(document.querySelector('[role="dialog"]')).toBeNull();
  expect(mocks.workspaceRemoved).not.toHaveBeenCalled();
  await menu("Workspace actions");
  await click(item("Delete workspace…"));
  await click(button("Delete workspace"));
  expect(mocks.api).toHaveBeenCalledWith(
    "DELETE",
    "/api/ui/universes/u/workspaces/ws",
  );
  expect(mocks.workspaceRemoved).toHaveBeenCalledOnce();
  expect(document.querySelector('[role="dialog"]')).toBeNull();
});

it("retains the workspace and reports deletion errors in the confirmation dialog", async () => {
  await render();
  mocks.api.mockImplementation(async (method) => {
    if (method === "DELETE")
      throw new ApiError(500, { error: "Could not delete workspace" });
    return tree();
  });
  await menu("Workspace actions");
  await click(item("Delete workspace…"));
  await click(button("Delete workspace"));
  expect(document.querySelector('[role="alert"]')?.textContent).toBe(
    "Could not delete workspace",
  );
  expect(mocks.workspaceRemoved).not.toHaveBeenCalled();
  expect(
    container.querySelector('[aria-label="File actions: docs/a #?.txt"]'),
  ).not.toBeNull();
});

it.each([true, false])(
  "hides workspace deletion without configuration permission (can edit: %s)",
  async (editable) => {
    mocks.editable = editable;
    mocks.configurable = false;
    await render();
    await menu("Workspace actions");
    expect(item("Delete workspace…")).toBeUndefined();
    expect(item("Rename workspace…")).toBeUndefined();
    expect(item("Download as ZIP")).toBeDefined();
    if (editable) expect(item("New file")).toBeDefined();
  },
);

function WorkspaceLocation() {
  return <output data-location>{useLocation().pathname}</output>;
}

it("renames a workspace in the picker while keeping the open file and unsaved edits", async () => {
  let workspace = {
    workspaceId: "ws",
    displayName: "Documents",
    revision: 3,
    files: 1,
  };
  mocks.api.mockImplementation(
    async (method: string, path: string, body?: { displayName: string }) => {
      if (method === "PATCH") {
        workspace = {
          ...workspace,
          displayName: body!.displayName,
          revision: 4,
        };
        return { workspace };
      }
      if (path.endsWith("/workspaces")) return [workspace];
      if (path.endsWith("/tree")) return { ...tree(), workspace };
      if (path.includes("/blobs/")) return { bytesBase64: "eA==", bytes: 1 };
      throw new Error(`Unexpected request: ${path}`);
    },
  );
  const client = createQueryClient();
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <MemoryRouter
          initialEntries={["/u/test/workspaces/ws/files/docs/a%20%23%3F.txt"]}
        >
          <WorkspaceLocation />
          <Routes>
            <Route
              path="/u/:handle/workspaces/:workspaceId/files/*"
              element={<WorkspacesPage />}
            />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>,
    ),
  );
  const editor = await waitForEditor();
  await act(async () => {
    Object.getOwnPropertyDescriptor(
      HTMLTextAreaElement.prototype,
      "value",
    )!.set!.call(editor, "unsaved edit");
    editor.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await menu("Workspace actions");
  await click(item("Rename workspace…"));
  expect(
    document.querySelector<HTMLInputElement>('[role="dialog"] input')?.value,
  ).toBe("Documents");
  expect((button("Rename") as HTMLButtonElement).disabled).toBe(true);
  await folderName("  Project notes  ");
  await click(button("Rename"));
  expect(mocks.api).toHaveBeenCalledWith(
    "PATCH",
    "/api/ui/universes/u/workspaces/ws",
    { displayName: "Project notes", expectedRevision: 3 },
  );
  expect(
    container.querySelector('[aria-label="Workspace"]')?.textContent,
  ).toContain("Project notes");
  expect(container.querySelector("[data-location]")?.textContent).toBe(
    "/u/test/workspaces/ws/files/docs/a%20%23%3F.txt",
  );
  expect(container.querySelector("textarea")).toBe(editor);
  expect(editor.value).toBe("unsaved edit");
  expect(document.querySelector('[role="dialog"]')).toBeNull();
});

it("allows workspace rename cancellation and keeps the name when the server refuses it", async () => {
  await render();
  await menu("Workspace actions");
  await click(item("Rename workspace…"));
  expect(
    document.querySelector<HTMLInputElement>('[role="dialog"] input')?.value,
  ).toBe("ws");
  await click(button("Cancel"));
  expect(mocks.api.mock.calls.some(([method]) => method === "PATCH")).toBe(
    false,
  );
  await menu("Workspace actions");
  await click(item("Rename workspace…"));
  await folderName("   ");
  expect((button("Rename") as HTMLButtonElement).disabled).toBe(true);
  await folderName("New name");
  mocks.api.mockImplementation(async (method) => {
    if (method === "PATCH")
      throw new ApiError(409, {
        error: "Workspace changed. Close this dialog and try again.",
      });
    return tree(4);
  });
  await click(button("Rename"));
  expect(document.querySelector('[role="alert"]')?.textContent).toContain(
    "Workspace changed",
  );
  expect(
    document.querySelector<HTMLInputElement>('[role="dialog"] input')?.value,
  ).toBe("New name");
});

it.each([true, false])(
  "leaves a deleted workspace and refreshes the picker (another workspace: %s)",
  async (hasOther) => {
    const workspace = {
      workspaceId: "ws",
      displayName: "Documents",
      revision: 3,
      files: 1,
    };
    const other = {
      ...workspace,
      workspaceId: "other",
      displayName: "Other workspace",
      files: 0,
    };
    let deleted = false;
    mocks.api.mockImplementation(async (method: string, path: string) => {
      if (method === "DELETE") {
        deleted = true;
        return { workspace };
      }
      if (path.endsWith("/workspaces"))
        return [...(deleted ? [] : [workspace]), ...(hasOther ? [other] : [])];
      if (path.endsWith("/tree")) {
        if (path.includes("/other/"))
          return {
            workspace: other,
            manifest: { root: { entries: {} }, totals: { files: 0, bytes: 0 } },
          };
        if (deleted) throw new ApiError(404, { error: "Workspace deleted" });
        return { ...tree(), workspace };
      }
      if (path.includes("/blobs/")) return { bytesBase64: "eA==", bytes: 1 };
      throw new Error(`Unexpected request: ${path}`);
    });
    const client = createQueryClient();
    await act(async () =>
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter
            initialEntries={["/u/test/workspaces/ws/files/docs/a%20%23%3F.txt"]}
          >
            <WorkspaceLocation />
            <Routes>
              <Route
                path="/u/:handle/workspaces/:workspaceId/files/*"
                element={<WorkspacesPage />}
              />
              <Route
                path="/u/:handle/workspaces/:workspaceId?"
                element={<WorkspacesPage />}
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      ),
    );
    await waitForEditor();
    await menu("Workspace actions");
    await click(item("Delete workspace…"));
    expect(document.querySelector('[role="dialog"]')?.textContent).toContain(
      "Documents",
    );
    await click(button("Delete workspace"));
    await waitForUi(() => {
      expect(container.querySelector("[data-location]")?.textContent).toBe(
        `/u/test/workspaces${hasOther ? "/other" : ""}`,
      );
    });
    expect(container.querySelector("textarea")).toBeNull();
    expect(container.textContent).not.toContain("Documents");
    expect(container.textContent).not.toContain("Workspace deleted");
    if (!hasOther) expect(container.textContent).toContain("No workspaces yet");
    expect(
      client
        .getQueryData<{ workspaceId: string }[]>(["workspaces", "u"])
        ?.some((row) => row.workspaceId === "ws"),
    ).toBe(false);
  },
);

it.each([
  ["Folder actions: docs", "docs", "renamed"],
  ["File actions: docs/a #?.txt", "docs/a #?.txt", "docs/renamed"],
])(
  "renames from %s using the revision shown when the dialog opened",
  async (label, path, destination) => {
    await render();
    await menu(label);
    await click(item("Rename…"));
    const input = document.querySelector<HTMLInputElement>(
      '[role="dialog"] input',
    )!;
    expect(input.value).toBe(path.split("/").at(-1));
    expect((button("Rename") as HTMLButtonElement).disabled).toBe(true);
    await waitForUi(() => {
      expect(input.selectionStart).toBe(0);
      expect(input.selectionEnd).toBe(
        label.startsWith("File") ? input.value.lastIndexOf(".") : input.value.length,
      );
    });
    await folderName("renamed");
    await click(button("Rename"));
    expect(writes()).toEqual([
      [
        "POST",
        "/api/ui/universes/u/workspaces/ws/rename",
        { path, name: "renamed", expectedRevision: 3 },
      ],
    ]);
    expect(mocks.renamed).toHaveBeenCalledWith(path, destination, { before: 3, after: 3 });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  },
);

it("keeps the rename dialog open for invalid names, conflicts and server failures", async () => {
  await render();
  await menu("File actions: docs/a #?.txt");
  await click(item("Rename…"));
  await folderName("../escape");
  await click(button("Rename"));
  expect(document.querySelector('[role="alert"]')).not.toBeNull();
  expect(writes()).toHaveLength(0);
  await folderName("new.txt");
  mocks.api.mockImplementation(async (method) => {
    if (method === "POST")
      throw new ApiError(409, {
        error: "Workspace changed. Close this dialog and try again.",
      });
    return tree(4);
  });
  await click(button("Rename"));
  expect(document.querySelector('[role="alert"]')?.textContent).toContain(
    "Workspace changed",
  );
  expect(
    document.querySelector<HTMLInputElement>('[role="dialog"] input')?.value,
  ).toBe("new.txt");
  expect(mocks.renamed).not.toHaveBeenCalled();
  await click(button("Cancel"));
  await menu("Folder actions: docs");
  await click(item("Rename…"));
  await folderName("new");
  mocks.api.mockImplementation(async () => tree(4));
  await click(button("Rename"));
  expect(writes().at(-1)?.[2].expectedRevision).toBe(4);
});

it.each([
  ["Workspace actions", ""],
  ["Folder actions: docs", "docs"],
])(
  "opens New file in the destination chosen from %s",
  async (label, parent) => {
    await render();
    await menu(label);
    await click(item("New file"));
    expect(mocks.newFile).toHaveBeenCalledWith(parent, 3);
  },
);

it.each([
  ["Workspace actions", "empty"],
  ["Folder actions: docs", "docs/empty"],
])("creates an empty folder from %s", async (label, path) => {
  await render();
  await menu(label);
  await click(item("New folder"));
  await folderName("empty");
  // Read a fresh revision when submitting, not the menu's original snapshot.
  mocks.api.mockImplementation(async () => tree(7));
  await click(button("Create folder"));
  expect(writes()).toEqual([
    [
      "POST",
      "/api/ui/universes/u/workspaces/ws/upload",
      {
        expectedRevision: 7,
        replace: false,
        entries: [{ kind: "directory", path }],
      },
    ],
  ]);
  expect(document.querySelector('[role="dialog"]')).toBeNull();
});

it("rejects invalid and existing folder names without writing and lets the user correct them", async () => {
  await render();
  await menu("Workspace actions");
  await click(item("New folder"));
  await folderName("../escape");
  await click(button("Create folder"));
  expect(document.querySelector('[role="alert"]')?.textContent).toContain(
    "without slashes",
  );
  await folderName("docs");
  await click(button("Create folder"));
  expect(document.querySelector('[role="alert"]')?.textContent).toContain(
    "already exists",
  );
  expect(writes()).toHaveLength(0);
  await folderName("new name");
  await click(button("Create folder"));
  expect(writes()).toHaveLength(1);
  expect(document.querySelector('[role="dialog"]')).toBeNull();
});

it("keeps the name after a create conflict so retry can use the latest revision", async () => {
  await render();
  await menu("Folder actions: docs");
  await click(item("New folder"));
  await folderName("empty");
  mocks.api.mockImplementation(async (method) => {
    if (method === "POST")
      throw new ApiError(409, { error: "Workspace changed" });
    return tree(4);
  });
  await click(button("Create folder"));
  expect(document.querySelector('[role="alert"]')).not.toBeNull();
  expect(
    document.querySelector<HTMLInputElement>('[role="dialog"] input')?.value,
  ).toBe("empty");
  mocks.api.mockImplementation(async () => tree(5));
  await click(button("Create folder"));
  expect(writes().at(-1)?.[2].expectedRevision).toBe(5);
  expect(document.querySelector('[role="dialog"]')).toBeNull();
});

it("does not recreate a parent folder deleted while the creation dialog was open", async () => {
  await render();
  await menu("Folder actions: docs");
  await click(item("New folder"));
  await folderName("empty");
  entries = {};
  await click(button("Create folder"));
  expect(document.querySelector('[role="alert"]')?.textContent).toContain(
    "parent folder no longer exists",
  );
  expect(writes()).toHaveLength(0);
});

it("puts workspace actions in one menu, and uploads new files without a modal", async () => {
  await render();
  expect(document.querySelector('[role="menuitem"]')).toBeNull();
  expect(button("Upload files")).toBeUndefined();
  await menu("Workspace actions");
  expect(item("New file")).toBeDefined();
  expect(item("Upload folder")).toBeDefined();
  expect(item("Download as ZIP")).toBeDefined();
  await click(item("Upload files"));
  await select([
    new File([new Uint8Array([0, 255])], "new.pdf", {
      type: "application/pdf",
    }),
  ]);
  await waitForWrites();
  expect(writes()[0]).toEqual([
    "POST",
    "/api/ui/universes/u/workspaces/ws/upload",
    {
      expectedRevision: 3,
      replace: false,
      entries: [
        {
          kind: "file",
          path: "new.pdf",
          sizeBytes: 2,
          blobRef: "sha256:" + "a".repeat(64),
          mediaType: "application/pdf",
        },
      ],
    },
  ]);
  expect(document.querySelector('[role="dialog"]')).toBeNull();
  expect(container.textContent).not.toContain("Upload complete");
});

it("uploads dropped files into the folder under the pointer without asking", async () => {
  await render();
  const event = new Event("drop", { bubbles: true, cancelable: true });
  Object.defineProperty(event, "dataTransfer", {
    value: {
      types: ["Files"],
      items: [
        { kind: "file", getAsFile: () => new File(["hello"], "note.txt") },
      ],
    },
  });
  await act(async () => {
    container.querySelector("[data-workspace-folder]")!.dispatchEvent(event);
  });
  expect(event.defaultPrevented).toBe(true);
  await waitForWrites();
  expect(writes()[0]?.[2].entries[0].path).toBe("docs/note.txt");
  expect(document.querySelector('[role="dialog"]')).toBeNull();
});

it("reports download failures in a dialog", async () => {
  await render();
  vi.stubGlobal(
    "fetch",
    vi.fn(async () =>
      Response.json({ error: "File no longer exists" }, { status: 404 }),
    ),
  );
  await menu("File actions: docs/a #?.txt");
  await click(item("Download"));
  expect(document.querySelector('[role="alertdialog"]')?.textContent).toContain(
    "404",
  );
  expect(container.querySelector('[role="status"]')).toBeNull();
});

it("replaces the selected file at its original path after confirmation", async () => {
  await render();
  await menu("File actions: docs/a #?.txt");
  expect(item("Download")).toBeDefined();
  expect(item("Delete file…")).toBeDefined();
  await click(item("Upload replacement…"));
  await select([new File(["new"], "different-name.txt")], true);
  expect(writes()).toHaveLength(0);
  await waitForUi(() => expect(document.body.textContent).toContain("Replace existing files?"));
  expect(document.body.textContent).toContain("docs/a #?.txt");
  await click(button("Replace and upload"));
  await waitForWrites();
  expect(writes()[0]?.[2]).toMatchObject({
    replace: true,
    expectedRevision: 3,
    entries: [{ path: "docs/a #?.txt", sizeBytes: 3 }],
  });
});

it("can skip existing files and upload the rest", async () => {
  await render();
  await menu("Folder actions: docs");
  await click(item("Upload files"));
  await select([
    new File(["replacement"], "a #?.txt"),
    new File(["new"], "new.txt"),
  ]);
  await waitForUi(() => expect(button("Skip existing")).toBeDefined());
  expect(writes()).toHaveLength(0);
  await click(button("Skip existing"));
  await waitForWrites();
  expect(writes()[0]?.[2]).toMatchObject({
    replace: false,
    entries: [{ path: "docs/new.txt" }],
  });
  expect(writes()[0]?.[2].entries).toHaveLength(1);
});

it("rechecks collisions after a concurrent edit instead of silently overwriting", async () => {
  await render();
  let failed = false;
  mocks.api.mockImplementation(async (method: string) => {
    if (method === "POST" && !failed) {
      failed = true;
      entries = { "new.txt": file };
      throw new ApiError(409, { error: "Workspace changed" });
    }
    return tree(failed ? 4 : 3);
  });
  await select([new File(["new"], "new.txt")]);
  await waitForUi(() => expect(document.querySelector('[role="alertdialog"]')?.textContent).toContain("Workspace changed"));
  expect(button("Replace and upload")).toBeUndefined();
  await click(button("Retry"));
  expect(writes()).toHaveLength(1);
  await waitForUi(() => expect(document.body.textContent).toContain("Replace existing files?"));
  await click(button("Replace and upload"));
  await waitForWrites(2);
  expect(writes()[1]?.[2]).toMatchObject({
    replace: true,
    expectedRevision: 4,
  });
});

it("confirms recursive folder deletion and reports the removed path", async () => {
  await render();
  await menu("Folder actions: docs");
  expect(item("Upload folder")).toBeDefined();
  expect(item("Download as ZIP")).toBeDefined();
  await click(item("Delete folder…"));
  expect(document.body.textContent).toContain(
    "all files and folders inside it",
  );
  expect(mocks.api.mock.calls.some(([method]) => method === "DELETE")).toBe(
    false,
  );
  await click(button("Delete folder"));
  expect(mocks.api).toHaveBeenCalledWith(
    "DELETE",
    "/api/ui/universes/u/workspaces/ws/entries?path=docs&expectedRevision=3",
  );
  expect(mocks.removed).toHaveBeenCalledWith("docs");
});

it("offers viewers only downloads", async () => {
  mocks.editable = false;
  await render();
  await menu("Folder actions: docs");
  expect(item("Download as ZIP")).toBeDefined();
  expect(item("Upload files")).toBeUndefined();
  expect(item("New folder")).toBeUndefined();
  expect(item("New file")).toBeUndefined();
  expect(item("Rename…")).toBeUndefined();
  expect(item("Delete folder…")).toBeUndefined();
});

it("downloads from the file menu with the original filename", async () => {
  await render();
  const fetchMock = vi.fn(async () => new Response(new Blob(["content"])));
  vi.stubGlobal("fetch", fetchMock);
  URL.createObjectURL = vi.fn(() => "blob:download");
  URL.revokeObjectURL = vi.fn();
  const names: string[] = [];
  vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (
    this: HTMLAnchorElement,
  ) {
    names.push(this.download);
  });
  await menu("File actions: docs/a #?.txt");
  await click(item("Download"));
  expect(fetchMock).toHaveBeenCalledWith(
    "/api/ui/universes/u/workspaces/ws/download?path=docs%2Fa+%23%3F.txt",
    { method: "HEAD", credentials: "same-origin" },
  );
  await waitForUi(() => expect(names).toEqual(["a #?.txt"]));
});

it("offers the open file’s actions in its detail header and on its row’s right-click", async () => {
  const snapshot = deferred<ReturnType<typeof tree>>();
  const content = deferred<{ bytesBase64: string; bytes: number }>();
  const workspace = {
    workspaceId: "ws",
    displayName: "Documents",
    revision: 3,
    files: 1,
  };
  mocks.api.mockImplementation(async (_method: string, path: string) => {
    if (path.endsWith("/workspaces")) return [workspace];
    if (path.endsWith("/tree")) return snapshot.promise;
    if (path.includes("/blobs/")) return content.promise;
    throw new Error(`Unexpected request: ${path}`);
  });
  const client = createQueryClient();
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <MemoryRouter
          initialEntries={["/u/test/workspaces/ws/files/docs/a%20%23%3F.txt"]}
        >
          <Routes>
            <Route
              path="/u/:handle/workspaces/:workspaceId/files/*"
              element={<WorkspacesPage />}
            />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>,
    ),
  );
  await waitForUi(() => expect(mocks.api).toHaveBeenCalledWith(
    "GET", "/api/ui/universes/u/workspaces/ws/tree",
  ));
  expect(container.querySelector("textarea")).toBeNull();
  await act(async () => snapshot.resolve({ ...tree(), workspace }));
  await waitForUi(() => {
    expect(mocks.api).toHaveBeenCalledWith(
      "GET",
      "/api/v1/universes/u/blobs/old/content",
    );
  });
  expect(container.querySelector('textarea[aria-label="File contents"]')).toBeNull();
  await act(async () => content.resolve({ bytesBase64: "eA==", bytes: 1 }));
  await waitForEditor();
  const menus = container.querySelectorAll(
    '[aria-label="File actions: docs/a #?.txt"]',
  );
  expect(menus).toHaveLength(1);
  expect(menus[0]!.closest("header")).not.toBeNull();
  expect(container.querySelector("li [aria-label^=\"File actions:\"]")).toBeNull();
  await contextMenu("docs/a #?.txt");
  await waitForUi(() => expect(item("Rename…")).toBeDefined());
  await act(async () => {
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  });
  expect(
    container.querySelector('textarea[aria-label="File contents"]'),
  ).not.toBeNull();
  const workspacePicker = container.querySelector('[aria-label="Workspace"]')!;
  const actions = container.querySelector('[aria-label="Workspace actions"]')!;
  expect(actions.textContent).toBe("");
  expect(workspacePicker.parentElement!.parentElement).toBe(
    actions.parentElement,
  );
  expect(
    container.querySelector('[aria-label="Workspace information"]'),
  ).toBeNull();
  await menu("Workspace actions");
  expect(
    document.querySelector('[aria-label="Workspace information"] dd')
      ?.textContent,
  ).toBe("1");
});

it.each(["", "docs"])(
  "creates and opens a new file relative to folder '%s'",
  async (parent) => {
    let revision = 3;
    const workspace = () => ({
      workspaceId: "ws",
      displayName: "Documents",
      revision,
      files: revision - 2,
    });
    const destination = `${parent ? `${parent}/` : ""}nested/note #?.txt`;
    mocks.api.mockImplementation(
      async (
        method: string,
        path: string,
        body?: { entries: { path: string }[] },
      ) => {
        if (path.endsWith("/workspaces")) return [workspace()];
        if (path.endsWith("/tree"))
          return { ...tree(), workspace: workspace() };
        if (path.endsWith("/upload") && method === "POST") {
          let directory = entries;
          const segments = body!.entries[0]!.path.split("/");
          const name = segments.pop()!;
          for (const segment of segments) {
            const entry = (directory[segment] ??= {
              kind: "directory",
              entries: {},
            });
            if (entry.kind !== "directory") throw new Error("Expected folder");
            directory = entry.entries;
          }
          directory[name] = { ...file, size_bytes: 0, blob_ref: "empty" };
          revision++;
          return { workspace: workspace() };
        }
        if (path.includes("/blobs/"))
          return { bytesBase64: path.endsWith("/empty/content") ? "" : "eA==", bytes: 0 };
        throw new Error(`Unexpected request: ${path}`);
      },
    );
    const client = createQueryClient();
    await act(async () =>
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter
            initialEntries={["/u/test/workspaces/ws/files/docs/a%20%23%3F.txt"]}
          >
            <Routes>
              <Route
                path="/u/:handle/workspaces/:workspaceId/files/*"
                element={<WorkspacesPage />}
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      ),
    );
    await waitForEditor();
    if (parent) await contextMenu(parent);
    else await menu("Workspace actions");
    await click(item("New file"));
    expect(document.querySelector('[role="dialog"]')?.textContent).toContain(
      `Create a file in ${parent || "the workspace root"}`,
    );
    await folderName("../escape.txt");
    await click(button("Create"));
    expect(writes()).toHaveLength(0);
    await folderName("nested/note #?.txt");
    await click(button("Create"));
    expect(writes()).toEqual([
      [
        "POST",
        "/api/ui/universes/u/workspaces/ws/upload",
        {
          expectedRevision: 3,
          replace: false,
          entries: [
            {
              kind: "file",
              path: destination,
              contentBase64: "",
              mediaType: "text/plain",
            },
          ],
        },
      ],
    ]);
    await waitForUi(() => {
      expect(
        container
          .querySelector('[role="treeitem"][aria-selected="true"]')
          ?.getAttribute("data-tree-path"),
      ).toBe(destination);
      expect(container.querySelector("textarea")?.value).toBe("");
    });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  },
);

it.each(["file", "folder", "move-file", "move-folder"])(
  "keeps an open file and unsaved edits when relocating its %s",
  async (kind) => {
    entries["other.txt"] = file;
    entries.archive = { kind: "directory", entries: {} };
    const workspace = {
      workspaceId: "ws",
      displayName: "Documents",
      revision: 3,
      files: 1,
    };
    let currentWorkspace = workspace;
    const destination =
      kind === "move-file" ? "archive/a #?.txt" : kind === "move-folder" ? "archive/docs/a #?.txt" : kind === "file" ? "docs/renamed #?.txt" : "renamed #?/a #?.txt";
    mocks.api.mockImplementation(
      async (method: string, path: string, body?: { name: string }) => {
        if (path.endsWith("/workspaces")) return [currentWorkspace];
        if (path.endsWith("/tree"))
          return { ...tree(), workspace: currentWorkspace };
        if (path.endsWith("/move") && method === "POST") {
          entries = {
            "other.txt": file,
            archive: { kind: "directory", entries: kind === "move-folder" ? { docs: entries.docs! } : { "a #?.txt": file } },
            ...(kind === "move-file" ? { docs: { kind: "directory" as const, entries: {} } } : {}),
          };
          currentWorkspace = { ...workspace, revision: 4 };
          return { workspace: currentWorkspace };
        }
        if (path.endsWith("/rename") && method === "POST") {
          if (kind === "folder") {
            entries = { [body!.name]: entries.docs!, "other.txt": file };
          } else {
            entries = {
              docs: { kind: "directory", entries: { [body!.name]: file } },
              "other.txt": file,
            };
          }
          currentWorkspace = { ...workspace, revision: 4 };
          return { workspace: currentWorkspace };
        }
        if (method === "PUT") return { workspace: { ...currentWorkspace, revision: 5 } };
        if (path.includes("/blobs/")) return { bytesBase64: "eA==", bytes: 1 };
        throw new Error(`Unexpected request: ${path}`);
      },
    );
    const client = createQueryClient();
    await act(async () =>
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter
            initialEntries={["/u/test/workspaces/ws/files/docs/a%20%23%3F.txt"]}
          >
            <Routes>
              <Route
                path="/u/:handle/workspaces/:workspaceId/files/*"
                element={<WorkspacesPage />}
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      ),
    );
    const editor = await waitForEditor();
    await act(async () => {
      Object.getOwnPropertyDescriptor(
        HTMLTextAreaElement.prototype,
        "value",
      )!.set!.call(editor, "unsaved edit");
      editor.dispatchEvent(new Event("input", { bubbles: true }));
    });
    if (kind.startsWith("move-")) {
      const transfer = internalTransfer();
      await entryDrag("dragstart", treeEntry(kind === "move-file" ? "docs/a #?.txt" : "docs"), transfer);
      await entryDrag("drop", treeEntry("archive"), transfer);
    } else {
    if (kind === "file") await menu("File actions: docs/a #?.txt");
    else await contextMenu("docs");
    await click(item("Rename…"));
    await folderName(kind === "file" ? "renamed #?.txt" : "renamed #?");
    await click(button("Rename"));
    }
    expect(container.querySelector("textarea")?.value).toBe("unsaved edit");
    expect(
      container
        .querySelector('[role="treeitem"][aria-selected="true"]')
        ?.getAttribute("data-tree-path"),
    ).toBe(destination);
    await click(button("Save"));
    expect(mocks.api).toHaveBeenCalledWith(
      "PUT",
      `/api/ui/universes/u/workspaces/ws/files/${destination.split("/").map(encodeURIComponent).join("/")}`,
      {
        contentText: "unsaved edit",
        expectedRevision: 4,
        mediaType: "text/plain",
      },
    );
    await act(async () => {
      const editor = container.querySelector("textarea")!;
      Object.getOwnPropertyDescriptor(
        HTMLTextAreaElement.prototype,
        "value",
      )!.set!.call(editor, "another edit");
      editor.dispatchEvent(new Event("input", { bubbles: true }));
    });
    // Ordinary navigation must still reset drafts, even for identical blobs.
    await click(
      container.querySelector(
        'a[href="/u/test/workspaces/ws/files/other.txt"]',
      ),
    );
    await waitForUi(() => {
      expect(container.querySelector("textarea")?.value).toBe("x");
    });
  },
);

it.each(["metaKey", "ctrlKey"] as const)(
  "saves the focused editor with %s+S and suppresses browser Save",
  async (modifier) => {
    const workspace = {
      workspaceId: "ws",
      displayName: "Documents",
      revision: 3,
      files: 1,
    };
    mocks.api.mockImplementation(async (method: string, path: string) => {
      if (method === "PUT") return { workspace: { ...workspace, revision: 4 } };
      if (path.endsWith("/workspaces")) return [workspace];
      if (path.endsWith("/tree")) return { ...tree(), workspace };
      if (path.includes("/blobs/")) return { bytesBase64: "eA==", bytes: 1 };
      throw new Error(`Unexpected request: ${path}`);
    });
    const client = createQueryClient();
    await act(async () =>
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter
            initialEntries={["/u/test/workspaces/ws/files/docs/a%20%23%3F.txt"]}
          >
            <Routes>
              <Route
                path="/u/:handle/workspaces/:workspaceId/files/*"
                element={<WorkspacesPage />}
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      ),
    );
    const editor = await waitForEditor();
    const pressSave = () => {
      const event = new KeyboardEvent("keydown", {
        key: "s",
        [modifier]: true,
        bubbles: true,
        cancelable: true,
      });
      editor.dispatchEvent(event);
      return event;
    };
    await act(async () => {
      editor.focus();
      expect(pressSave().defaultPrevented).toBe(true);
    });
    expect(
      mocks.api.mock.calls.filter(([method]) => method === "PUT"),
    ).toHaveLength(0);
    await act(async () => {
      Object.getOwnPropertyDescriptor(
        HTMLTextAreaElement.prototype,
        "value",
      )!.set!.call(editor, "edited");
      editor.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      expect(pressSave().defaultPrevented).toBe(true);
    });
    expect(mocks.api).toHaveBeenCalledWith(
      "PUT",
      "/api/ui/universes/u/workspaces/ws/files/docs/a%20%23%3F.txt",
      { contentText: "edited", expectedRevision: 3, mediaType: "text/plain" },
    );
  },
);

it.each([
  ["report.PDF", undefined, "PDF payload"],
  ["document", "Application/PDF; version=1.7", "PDF payload"],
  ["document.bin", "application/octet-stream", "%PDF-1.7\n"],
])(
  "opens %s as a PDF instead of editable text",
  async (name, mediaType, content) => {
    Object.defineProperty(navigator, "pdfViewerEnabled", {
      configurable: true,
      value: true,
    });
    URL.createObjectURL = vi.fn(() => "blob:workspace-pdf");
    URL.revokeObjectURL = vi.fn();
    entries = {
      [name]: { ...file, ...(mediaType ? { media_type: mediaType } : {}) },
    };
    const workspace = { workspaceId: "ws", revision: 3, files: 1 };
    mocks.api.mockImplementation(async (_method: string, path: string) => {
      if (path.endsWith("/workspaces")) return [workspace];
      if (path.endsWith("/tree")) return { ...tree(), workspace };
      if (path.includes("/blobs/"))
        return { bytesBase64: btoa(content), bytes: content.length };
      throw new Error(`Unexpected request: ${path}`);
    });
    const client = createQueryClient();
    await act(async () =>
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter
            initialEntries={[`/u/test/workspaces/ws/files/${name}`]}
          >
            <Routes>
              <Route
                path="/u/:handle/workspaces/:workspaceId/files/*"
                element={<WorkspacesPage />}
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      ),
    );
    await waitForUi(() => {
      expect(container.querySelector("iframe")?.getAttribute("src")).toBe(
        "blob:workspace-pdf",
      );
    });
    expect(container.querySelector("textarea")).toBeNull();
    expect(button("Save")).toBeUndefined();
    expect(button("Saved")).toBeUndefined();
  },
);

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}

it.each([
  ["button", false],
  ["metaKey", true],
  ["ctrlKey", false],
] as const)(
  "keeps the editor stable through a delayed %s save and refresh",
  async (trigger, keepTyping) => {
    const write = deferred<unknown>();
    const refreshedTree = deferred<unknown>();
    const refreshedBlob = deferred<unknown>();
    let saved = false;
    let readingNewBlob = false;
    const workspace = {
      workspaceId: "ws",
      displayName: "Documents",
      revision: 3,
      files: 1,
    };
    mocks.api.mockImplementation(async (method: string, path: string) => {
      if (method === "PUT") return write.promise;
      if (path.endsWith("/workspaces")) return [workspace];
      if (path.endsWith("/tree"))
        return saved ? refreshedTree.promise : { ...tree(), workspace };
      if (path.includes("/blobs/"))
        return readingNewBlob
          ? refreshedBlob.promise
          : { blobRef: "old", bytesBase64: "eA==", bytes: 1 };
      throw new Error(`Unexpected request: ${path}`);
    });
    const client = createQueryClient();
    await act(async () =>
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter
            initialEntries={["/u/test/workspaces/ws/files/docs/a%20%23%3F.txt"]}
          >
            <Routes>
              <Route
                path="/u/:handle/workspaces/:workspaceId/files/*"
                element={<WorkspacesPage />}
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      ),
    );
    const editor = await waitForEditor();
    const edit = async (value: string) =>
      act(async () => {
        editor.focus();
        Object.getOwnPropertyDescriptor(
          HTMLTextAreaElement.prototype,
          "value",
        )!.set!.call(editor, value);
        editor.dispatchEvent(new Event("input", { bubbles: true }));
        editor.setSelectionRange(2, 5);
        editor.scrollTop = 80;
      });
    await edit("saved content");
    await act(async () => {
      if (trigger === "button") button("Save")!.click();
      else
        editor.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "s",
            [trigger]: true,
            bubbles: true,
            cancelable: true,
          }),
        );
    });
    await waitForUi(() => expect(button("Saving…")).toBeDefined());
    if (keepTyping) await edit("newer unsaved content");
    const stable = () => {
      expect(container.querySelector("textarea")).toBe(editor);
      expect(editor.value).toBe(
        keepTyping ? "newer unsaved content" : "saved content",
      );
      expect(document.activeElement).toBe(editor);
      expect([
        editor.selectionStart,
        editor.selectionEnd,
        editor.scrollTop,
      ]).toEqual([2, 5, 80]);
    };
    await act(async () => {
      saved = true;
      write.resolve({ workspace: { ...workspace, revision: 4 } });
    });
    stable();
    await act(async () => {
      readingNewBlob = true;
      entries = {
        docs: {
          kind: "directory",
          entries: {
            "a #?.txt": { ...file, blob_ref: "saved", size_bytes: 13 },
          },
        },
      };
      refreshedTree.resolve({
        ...tree(4),
        workspace: { ...workspace, revision: 4 },
      });
    });
    await waitForUi(() => expect(
      mocks.api.mock.calls.filter(([method, path]) => method === "GET" && path.includes("/blobs/")),
    ).toHaveLength(2));
    stable();
    expect(
      mocks.api.mock.calls.filter(
        ([method, path]) => method === "GET" && path.includes("/blobs/"),
      ),
    ).toHaveLength(2);
    await act(async () => {
      refreshedBlob.resolve({
        blobRef: "saved",
        bytesBase64: btoa("saved content"),
        bytes: 13,
      });
    });
    await waitForUi(() => {
      expect(client.isFetching()).toBe(0);
      expect(button(keepTyping ? "Save" : "Saved")).toBeDefined();
    });
    stable();
    // Saved, it ignores presses (aria-disabled) rather than being disabled.
    expect(
      button(keepTyping ? "Save" : "Saved")!.getAttribute("aria-disabled") === "true",
    ).toBe(!keepTyping);
  },
);

function internalTransfer() {
  const data = new Map<string, string>();
  return {
    get types() { return [...data.keys()]; },
    setData: (type: string, value: string) => { data.set(type, value); },
    getData: (type: string) => data.get(type) ?? "",
    effectAllowed: "uninitialized",
    dropEffect: "none",
  };
}
async function entryDrag(type: string, target: Element, transfer: ReturnType<typeof internalTransfer>) {
  const event = new Event(type, { bubbles: true, cancelable: true });
  Object.defineProperty(event, "dataTransfer", { value: transfer });
  await act(async () => { target.dispatchEvent(event); });
  return event;
}
function treeEntry(path: string) {
  const entry = [...container.querySelectorAll<HTMLElement>("[data-tree-path]")]
    .find((entry) => entry.dataset.treePath === path)?.querySelector("[data-tree-entry]");
  if (!entry) throw new Error(`Missing tree entry: ${path}`);
  return entry;
}

it.each([
  ["docs/a #?.txt", "", "a #?.txt"],
  ["docs", "archive", "archive/docs"],
  ["docs/a #?.txt", "archive", "archive/a #?.txt"],
])("drags %s into %s using the revision at drag start", async (path, parent, destination) => {
  entries.archive = { kind: "directory", entries: {} };
  await render(true);
  const transfer = internalTransfer();
  expect(treeEntry(path).getAttribute("draggable")).toBe("true");
  await entryDrag("dragstart", treeEntry(path), transfer);
  expect(transfer.effectAllowed).toBe("move");
  // A later refresh must not silently change the revision the user moved from.
  await act(async () => { transferClient.setQueryData(["workspace-tree", "u", "ws"], tree(4)); });
  const target = parent ? treeEntry(parent) : container.querySelector("[data-workspace-root]")!;
  await entryDrag("dragover", target, transfer);
  expect(transfer.dropEffect).toBe("move");
  expect(container.querySelector('[role="status"]')?.textContent).toContain("Drop to move into");
  await entryDrag("drop", target, transfer);
  expect(writes()).toEqual([[
    "POST", "/api/ui/universes/u/workspaces/ws/move",
    { path, destination, expectedRevision: 3 },
  ]]);
  expect(mocks.renamed).toHaveBeenCalledWith(path, destination, { before: 3, after: 3 });
  expect(container.querySelector('[data-workspace-drop-target="true"]')).toBeNull();
});

it("blocks self, descendant, same-parent and foreign workspace drops", async () => {
  entries = { docs: { kind: "directory", entries: { nested: { kind: "directory", entries: {} } } } };
  await render(true);
  for (const target of [treeEntry("docs"), treeEntry("docs/nested"), container.querySelector("[data-workspace-root]")!]) {
    const transfer = internalTransfer();
    await entryDrag("dragstart", treeEntry("docs"), transfer);
    await entryDrag("dragover", target, transfer);
    expect(transfer.dropEffect).toBe("none");
    await entryDrag("drop", target, transfer);
  }
  const foreign = internalTransfer();
  foreign.setData("application/x-lightspeed-workspace-entry", "foreign.txt");
  await entryDrag("dragover", treeEntry("docs"), foreign);
  expect(foreign.dropEffect).toBe("none");
  await entryDrag("drop", treeEntry("docs"), foreign);
  expect(writes()).toEqual([]);
});

it("disables entry drags for viewers", async () => {
  mocks.editable = false;
  await render(true);
  expect(treeEntry("docs").getAttribute("draggable")).toBe("false");
  expect(treeEntry("docs/a #?.txt").getAttribute("draggable")).toBe("false");
  const transfer = internalTransfer();
  expect((await entryDrag("dragstart", treeEntry("docs"), transfer)).defaultPrevented).toBe(true);
  expect(transfer.types).toEqual([]);
});

it("reports move collisions and server conflicts without relocating the editor", async () => {
  entries["a #?.txt"] = file;
  await render(true);
  const target = container.querySelector("[data-workspace-root]")!;
  const transfer = internalTransfer();
  await entryDrag("dragstart", treeEntry("docs/a #?.txt"), transfer);
  await entryDrag("drop", target, transfer);
  expect(writes()).toEqual([]);
  expect(document.querySelector('[role="alertdialog"]')?.textContent).toContain("already exists");
  expect(button("Retry")).toBeUndefined();
  await click(button("Close"));
  delete entries["a #?.txt"];
  mocks.api.mockImplementation(async (method: string) => {
    if (method === "POST") throw new ApiError(409, { error: "Workspace changed. Reload and try the move again." });
    return tree();
  });
  await entryDrag("dragstart", treeEntry("docs/a #?.txt"), transfer);
  await entryDrag("drop", target, transfer);
  expect(document.body.textContent).toContain("Workspace changed");
  expect(mocks.renamed).not.toHaveBeenCalled();
});

it.each(["changed", "deleted"])("preserves a dirty draft when its file is externally %s", async (change) => {
  const workspace = { workspaceId: "ws", revision: 3, files: 1 };
  mocks.api.mockImplementation(async (_method: string, path: string) => {
    if (path.endsWith("/workspaces")) return [workspace];
    if (path.endsWith("/tree")) return { ...tree(), workspace };
    if (path.endsWith("/blobs/old/content")) return { bytesBase64: btoa("original"), bytes: 8 };
    if (path.endsWith("/blobs/external/content")) return { bytesBase64: btoa("external"), bytes: 8 };
    throw new Error(`Unexpected request: ${path}`);
  });
  const client = createQueryClient();
  await act(async () => root.render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={["/u/test/workspaces/ws/files/docs/a%20%23%3F.txt"]}>
        <Routes><Route path="/u/:handle/workspaces/:workspaceId/files/*" element={<WorkspacesPage />} /></Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  ));
  const editor = await waitForEditor();
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(editor, "my draft");
    editor.dispatchEvent(new Event("input", { bubbles: true }));
  });
  expect((button("Save") as HTMLButtonElement).disabled).toBe(false);
  await act(async () => {
    workspace.revision = 4;
    entries = change === "deleted" ? {} : { docs: { kind: "directory", entries: { "a #?.txt": { ...file, blob_ref: "external" } } } };
    client.setQueryData(["workspace-tree", "u", "ws"], { ...tree(4), workspace: { ...workspace, revision: 4 } });
  });
  await waitForUi(() => expect(container.textContent).toContain("Your draft is preserved"));
  expect(container.querySelector("textarea")!.value).toBe("my draft");
  expect((button("Save") as HTMLButtonElement).disabled).toBe(true);
  await act(async () => { editor.dispatchEvent(new KeyboardEvent("keydown", { key: "s", ctrlKey: true, bubbles: true, cancelable: true })); });
  expect(mocks.api.mock.calls.filter(([method]) => method === "PUT")).toHaveLength(0);
  if (change === "changed") {
    await waitForUi(() => expect(client.isFetching()).toBe(0));
    await click(button("Discard draft and reload"));
    await waitForUi(() => expect(container.querySelector("textarea")!.value).toBe("external"));
  }
});

/// Selection mode starts from the workspace actions menu.
async function startSelecting() {
  await menu("Workspace actions");
  await click(item("Select files and folders"));
}

async function renderSelecting() {
  entries = {
    archive: { kind: "directory", entries: {} },
    docs: { kind: "directory", entries: { "a #?.txt": file } },
    "one.txt": file,
    "two.txt": file,
  };
  await act(async () =>
    root.render(
      <QueryClientProvider client={transferClient}>
        <WorkspaceTransfers universeId="u" workspaceId="ws" onRemoved={mocks.removed} onRenamed={mocks.renamed}>
          <WorkspaceActionsMenu kind="workspace" />
          <WorkspaceSelectionBar />
          <MemoryRouter>
            <WorkspaceDropArea>
              <WorkspaceFileTree entries={entries} universeId="universe" handle="test" workspaceId="ws" activePath={undefined} />
            </WorkspaceDropArea>
          </MemoryRouter>
        </WorkspaceTransfers>
      </QueryClientProvider>,
    ),
  );
  await waitForUi(() => expect(transferClient.getQueryState(["workspace-tree", "u", "ws"])?.status).toBe("success"));
  await expandAllFolders();
  await startSelecting();
}
const selectedCount = () =>
  container.querySelector('[role="status"]')?.textContent;
async function tick(...paths: string[]) {
  for (const path of paths) await click(treeEntry(path));
}

it("enters selection mode from the workspace menu and leaves it by Cancel or Escape", async () => {
  await renderSelecting();
  await click(button("Cancel"));
  expect(container.querySelector('[role="checkbox"]')).toBeNull();
  await menu("Workspace actions");
  await click(item("Select files and folders"));
  await tick("one.txt");
  expect(selectedCount()).toBe("1 selected");
  await click(button("Cancel"));
  expect(selectedCount()).toBeUndefined();
  await startSelecting();
  // Leaving cleared the selection.
  expect(selectedCount()).toBe("0 selected");
  await act(async () => {
    treeEntry("one.txt").closest('[role="treeitem"]')!.dispatchEvent(
      new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }),
    );
  });
  expect(container.querySelector('[role="checkbox"]')).toBeNull();
});

it("deletes the selection after one confirmation, in one request", async () => {
  await renderSelecting();
  await tick("one.txt", "two.txt", "docs", "docs/a #?.txt");
  expect(selectedCount()).toBe("4 selected");
  // The file inside a ticked folder goes with it.
  await click(button("Delete 3"));
  expect(document.querySelector('[role="dialog"]')?.textContent).toContain("Delete 3 items?");
  expect(writes()).toEqual([]);
  await click(button("Delete 3 items"));
  expect(writes()).toEqual([[
    "POST", "/api/ui/universes/u/workspaces/ws/entries/delete",
    { paths: ["one.txt", "two.txt", "docs"], expectedRevision: 3 },
  ]]);
  expect(mocks.removed.mock.calls).toEqual([["one.txt"], ["two.txt"], ["docs"]]);
  // Done: selection mode is left.
  await waitForUi(() => expect(container.querySelector('[role="checkbox"]')).toBeNull());
});

it("moves the selection into the folder picked, in one request", async () => {
  await renderSelecting();
  await tick("one.txt", "docs");
  await click(button("Move 2"));
  const radio = (name: string) =>
    document.querySelector<HTMLInputElement>(`[role="dialog"] input[aria-label="${name}"]`)!;
  // Not into a moving folder; where they all are already moves nothing.
  expect(radio("/docs").disabled).toBe(true);
  await click(radio("Workspace root /"));
  expect(button("Move")?.disabled).toBe(true);
  await click(radio("/archive"));
  await click(button("Move"));
  expect(writes()).toEqual([[
    "POST", "/api/ui/universes/u/workspaces/ws/entries/move",
    { paths: ["one.txt", "docs"], parent: "archive", expectedRevision: 3 },
  ]]);
  expect(mocks.renamed.mock.calls).toEqual([
    ["one.txt", "archive/one.txt", { before: 3, after: 3 }],
    ["docs", "archive/docs", { before: 3, after: 3 }],
  ]);
  await waitForUi(() => expect(document.querySelector('[role="dialog"]')).toBeNull());
  expect(container.querySelector('[role="checkbox"]')).toBeNull();
});

it("drags the whole selection from a ticked row, and one entry from any other", async () => {
  await renderSelecting();
  await tick("one.txt", "two.txt");
  const transfer = internalTransfer();
  await entryDrag("dragstart", treeEntry("two.txt"), transfer);
  // Where they all are already is no target.
  await entryDrag("dragover", container.querySelector("[data-workspace-root]")!, transfer);
  expect(transfer.dropEffect).toBe("none");
  await entryDrag("dragover", treeEntry("archive"), transfer);
  expect(transfer.dropEffect).toBe("move");
  await entryDrag("drop", treeEntry("archive"), transfer);
  await waitForWrites();
  expect(writes()[0]).toEqual([
    "POST", "/api/ui/universes/u/workspaces/ws/entries/move",
    { paths: ["one.txt", "two.txt"], parent: "archive", expectedRevision: 3 },
  ]);
  await startSelecting();
  await tick("one.txt");
  const single = internalTransfer();
  await entryDrag("dragstart", treeEntry("docs/a #?.txt"), single);
  await entryDrag("drop", treeEntry("archive"), single);
  await waitForWrites(2);
  expect(writes()[1]).toEqual([
    "POST", "/api/ui/universes/u/workspaces/ws/move",
    { path: "docs/a #?.txt", destination: "archive/a #?.txt", expectedRevision: 3 },
  ]);
});

it("keeps the selection and reports a conflict when the workspace changed", async () => {
  await renderSelecting();
  mocks.api.mockImplementation(async (method: string) => {
    if (method === "POST") throw new ApiError(409, { error: "Workspace changed. Review the selection and try again." });
    return tree();
  });
  await tick("one.txt", "two.txt");
  await click(button("Delete 2"));
  await click(button("Delete 2 items"));
  expect(document.querySelector('[role="alert"]')?.textContent).toContain("Workspace changed");
  expect(mocks.removed).not.toHaveBeenCalled();
  await click(button("Close"));
  expect(selectedCount()).toBe("2 selected");
  await click(button("Move 2"));
  await click(document.querySelector<HTMLInputElement>('[role="dialog"] input[aria-label="/archive"]'));
  await click(button("Move"));
  expect(document.querySelector('[role="alert"]')?.textContent).toContain("Workspace changed");
  expect(mocks.renamed).not.toHaveBeenCalled();
  expect(selectedCount()).toBe("2 selected");
});

/// Makes an installed template own the workspace, with these contents.
function own(contents: "managed" | "open") {
  const reads = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method: string, path: string, ...rest: unknown[]) =>
    method === "GET" && path === "/api/v1/platform/universes/u/templates"
      ? {
          templates: [],
          resources: [{
            kind: "workspace", resourceId: "ws", contents, templateId: "t-skills", templateHandle: "skills", templateDisplayName: "Skills kit",
          }],
        }
      : reads(method, path, ...rest));
}
async function ownershipRead() {
  await waitForUi(() => expect(transferClient.getQueryState(["universe-templates", "u"])?.status).toBe("success"));
}
const disabled = (...labels: string[]) => labels.map((label) => item(label)?.hasAttribute("disabled"));

it("keeps a managed workspace read-only throughout, and names its template", async () => {
  own("managed");
  await render();
  await ownershipRead();
  await menu("Folder actions: docs");
  expect(["New file", "New folder", "Upload files", "Upload folder", "Rename…", "Delete folder…"].map(item)).toEqual([undefined, undefined, undefined, undefined, undefined, undefined]);
  expect(item("Download as ZIP")?.hasAttribute("disabled")).toBe(false);
  await menu("Folder actions: docs");
  await menu("File actions: docs/a #?.txt");
  expect(["Upload replacement…", "Rename…", "Delete file…"].map(item)).toEqual([undefined, undefined, undefined]);
  await menu("File actions: docs/a #?.txt");
  await menu("Workspace actions");
  expect(item("Select files and folders")).toBeUndefined();
  expect(disabled("Rename workspace…", "Delete workspace…")).toEqual([true, true]);
  expect(document.querySelector('[role="menu"]')?.textContent).toContain("Managed by template Skills kit");
  expect(writes()).toEqual([]);
});

it("neither drags nor drops into a managed workspace", async () => {
  own("managed");
  await render(true);
  await ownershipRead();
  expect(["docs", "docs/a #?.txt"].map((path) => treeEntry(path).getAttribute("draggable"))).toEqual(["false", "false"]);
  expect((await entryDrag("dragstart", treeEntry("docs"), internalTransfer())).defaultPrevented).toBe(true);
  expect((await drag("dragover", treeEntry("docs"))).dropEffect).toBe("none");
  await drag("drop", treeEntry("docs"));
  expect(writes()).toEqual([]);
});

it("writes an open owned workspace's files, but neither renames nor deletes the workspace", async () => {
  own("open");
  await render();
  await ownershipRead();
  await menu("Folder actions: docs");
  expect(disabled("New file", "New folder", "Upload files", "Upload folder", "Rename…", "Delete folder…")).toEqual([false, false, false, false, false, false]);
  await menu("Folder actions: docs");
  await menu("Workspace actions");
  expect(disabled("New file", "Upload files", "Select files and folders", "Rename workspace…", "Delete workspace…")).toEqual([false, false, false, true, true]);
  expect(document.querySelector('[role="menu"]')?.textContent).toContain("Created by template Skills kit");
  expect(writes()).toEqual([]);
});
