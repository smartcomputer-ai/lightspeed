// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AdminTemplatePage } from "./AdminTemplatePage";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const ID = "template-starter";
const template = {
  id: ID, handle: "starter", displayName: "Starter kit", description: "The default model and a docs server.",
  tags: ["starter", "mcp"], metadata: { vendor: "lightspeed" }, contentHash: "0123456789abcdef".repeat(4), entryCount: 3,
  rules: [
    { scope: "deployment", organizationId: null, organizationHandle: null, mode: "required", takeOver: false, starter: false },
    { scope: "personalOrganizations", organizationId: null, organizationHandle: null, mode: "offered", takeOver: false, starter: true },
  ],
  linkCount: 2, pendingCount: 0, incompleteCount: 1, updatedBy: "ada@example.com", updatedAt: "2026-08-14T10:00:00.000Z",
  content: {
    displayName: "Starter kit",
    credentials: [{ credentialId: "tracker-token", displayName: "Tracker", audience: "https://tracker.example.com" }],
    modelDefaults: { agentRun: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-opus-5" } },
    mcpServers: [{ serverId: "docs", displayName: "Docs", serverUrl: "https://docs.example.com/mcp", defaultServerLabel: "docs", allowedTools: ["search"] }],
    profiles: [{ profileId: "starter", displayName: "Starter", description: "Looks things up." }],
    vaults: ["analyst-keys"],
    workspaces: [{
      workspaceId: "team-docs", displayName: "Team docs",
      files: [
        { path: "prompts/style.md", content: "Write in plain English." },
        { path: "skills/review", directory: [{ path: "SKILL.md", content: "# Review" }, { path: "run.sh", contentBase64: "ZWNobw==", executable: true }] },
      ],
    }, {
      workspaceId: "assets", contents: "managed", snapshotRef: `sha256:${"ab".repeat(32)}`,
    }],
  },
};
const link = (handle: string, overrides: Record<string, unknown> = {}) => ({
  universeId: `u-${handle}`, universeHandle: handle, organizationId: "org", templateId: ID, templateHandle: "starter", mode: "required",
  takeOver: false, starter: false, status: "applied", upToDate: true, appliedAt: "2026-08-14T10:05:00.000Z", nextAttemptAt: null, attempts: 1, report: null, ...overrides,
});
const links = [
  link("lab", {
    status: "incomplete",
    report: {
      hash: "x", startedAt: "2026-08-14T10:05:00.000Z", finishedAt: "2026-08-14T10:05:01.000Z",
      entries: [
        { kind: "modelDefault", resourceId: "agentRun", outcome: "unchanged" },
        { kind: "mcpServer", resourceId: "docs", outcome: "skipped", heldByTemplate: "analyst-tools", message: "The template analyst-tools owns this id." },
        { kind: "profile", resourceId: "starter", outcome: "created" },
      ],
    },
  }),
  link("notes", { upToDate: false }),
  link("mine", { mode: "offered", starter: true, status: "copied" }),
  link("gone", { mode: "offered", status: "removing" }),
];
/// What deleting does: the installs are uninstalled, the copy stays.
const removal = [
  ...links.slice(0, 2).map((entry) => ({
    universeId: entry.universeId, handle: entry.universeHandle, organizationId: "org", templateId: ID, templateHandle: "starter",
    link: "removed", entries: [{ kind: "mcpServer", resourceId: "docs", action: "remove" }], dependents: [], missingVaults: [],
  })),
  { universeId: "u-mine", handle: "mine", organizationId: "org", templateId: ID, templateHandle: "starter", link: "copied", entries: [], dependents: [], missingVaults: [] },
];
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (method === "GET" && path === "/api/v1/platform/templates/starter") return { template, links };
    if (method === "POST" && path === `/api/v1/platform/templates/${ID}/apply`) return { links: 2 };
    if (method === "DELETE" && path === `/api/v1/platform/templates/${ID}`) return { changes: removal };
    if (method === "GET" && path === "/api/v1/platform/templates") return { templates: [] };
    throw new Error(`Unexpected request: ${method} ${path}`);
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  container.remove();
  vi.unstubAllGlobals();
});

function Location() {
  return <p data-testid="location">{useLocation().pathname}</p>;
}
async function show() {
  await act(async () => root.render(
    <QueryClientProvider client={client}><MemoryRouter initialEntries={["/admin/platform/templates/starter"]}>
      <Routes>
        <Route path="/admin/platform/templates/:template" element={<AdminTemplatePage />} />
        <Route path="*" element={<Location />} />
      </Routes>
    </MemoryRouter></QueryClientProvider>,
  ));
  await waitForUi(() => expect(container.textContent).toContain("Starter kit"));
}
const button = (label: string, scope: ParentNode = document.body) => [...scope.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.trim() === label);
async function click(target: HTMLElement | null | undefined) {
  expect(target).toBeTruthy();
  await act(async () => target!.click());
  await waitForUi(() => expect(client.isFetching() + client.isMutating()).toBe(0));
}
const writes = () => mocks.api.mock.calls.filter(([method]) => method !== "GET").map(([method, path, body]) => [method, path, body]);

it("shows the document read-only, its rules and each universe it is installed in with its status and report", async () => {
  await show();
  expect(container.querySelector("h1")?.textContent).toBe("Starter kit");
  expect(container.textContent).toContain("The default model and a docs server.");
  expect(container.textContent).toContain("vendor: lightspeed");
  expect([...container.querySelectorAll('[aria-label="Rules"] > li')].map((item) => item.textContent)).toEqual([
    "All universes · required", "Personal · offered, starter copy",
  ]);
  // Each section readably, in apply order.
  expect(container.querySelector('[aria-label="Shared vaults"]')?.textContent).toBe("analyst-keys");
  expect(container.querySelector('[aria-label="Credentials"]')?.textContent).toContain("Tracker tracker-token");
  expect(container.querySelector('[aria-label="Model defaults"]')?.textContent).toContain("anthropic · claude-opus-5");
  expect(container.querySelector('[aria-label="MCP servers"]')?.textContent).toContain("https://docs.example.com/mcp · 1 tool");
  expect(container.querySelector('[aria-label="Workspaces"]')?.textContent).toContain("Team docs team-docs");
  // Files by path and size, never their content.
  expect([...container.querySelectorAll('[aria-label="Files in team-docs"] li')].map((item) => item.textContent)).toEqual([
    "prompts/style.md23 bytes", "skills/review/2 files, 12 bytes",
  ]);
  // Files kept in the template store are named by their snapshot.
  expect(container.querySelector('[aria-label="Workspaces"]')?.textContent).toContain(`Files in the template store, snapshot ${"ab".repeat(6)}`);
  expect(container.querySelector('[aria-label="Profiles"]')?.textContent).toContain("Starter starter");
  const block = container.querySelector('[aria-label="Template document"]')!;
  const source = block.querySelector("pre code")!.textContent!;
  const raw = JSON.parse(source) as Record<string, unknown>;
  expect(raw).toMatchObject({
    schemaVersion: 1, kind: "template", handle: "starter", tags: ["starter", "mcp"], vaults: ["analyst-keys"],
    appliesTo: [{ scope: "deployment", mode: "required" }, { scope: "personalOrganizations", mode: "offered", starter: true }],
    workspaces: [{ workspaceId: "team-docs", files: [{ path: "prompts/style.md", size: "23 bytes" }, { path: "skills/review", directory: "2 files, 12 bytes" }] }, { workspaceId: "assets", snapshotRef: `sha256:${"ab".repeat(32)}` }],
  });
  expect(raw.displayName).toBe("Starter kit");
  expect(JSON.stringify(raw)).not.toContain("plain English");
  const writeText = vi.fn().mockResolvedValue(undefined);
  vi.stubGlobal("navigator", { clipboard: { writeText } });
  await click(block.querySelector<HTMLButtonElement>('button[aria-label="Copy"]'));
  expect(writeText).toHaveBeenCalledWith(source);
  // Links with their status; the report names who holds a skipped id.
  const items = [...container.querySelectorAll('[aria-label="Installed in"] > li')];
  expect(items.map((item) => item.querySelector("[data-slot=badge]")?.textContent)).toEqual(["Removing…", "Incomplete", "Copied", "Out of date"]);
  expect(items[0]!.textContent).toContain("Removing what it managed");
  expect(items[1]!.textContent).toContain("Skipped");
  expect(items[1]!.textContent).toContain("Held by the template analyst-tools");
  expect(items[2]!.textContent).toContain("Chosen by the universe, starter copy");
  expect(items[3]!.querySelector("details")).toBeNull();
  expect(container.textContent).toContain("Templates are written as documents and applied with lightspeed config apply.");
});

it("applies the template to every universe it is installed in again", async () => {
  await show();
  await click(button("Apply to all"));
  expect(writes()).toEqual([["POST", `/api/v1/platform/templates/${ID}/apply`, undefined]]);
  expect(container.querySelector('[role="status"]')?.textContent).toBe("2 universes will get the template again.");
});

it("deletes after a check that lists what each uninstall removes", async () => {
  await show();
  await click(button("Delete template", container));
  const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  expect(dialog.textContent).toContain("It is uninstalled from 2 universes, and what it manages there is removed, as listed.");
  expect([...dialog.querySelectorAll('[aria-label="Plan"] > li > p:first-child')].map((item) => item.textContent)).toEqual([
    "Uninstall starter in lab · 1 to remove", "Uninstall starter in notes · 1 to remove", "Copy starter in mine · Nothing to write",
  ]);
  expect(dialog.textContent).toContain("Will remove: MCP server docs");
  expect(writes()).toEqual([["DELETE", `/api/v1/platform/templates/${ID}`, { dryRun: true }]]);
  await click(button("Delete template", dialog));
  await waitForUi(() => expect(document.body.querySelector('[data-testid="location"]')?.textContent).toBe("/admin/platform/templates"));
  expect(writes()).toEqual([
    ["DELETE", `/api/v1/platform/templates/${ID}`, { dryRun: true }],
    ["DELETE", `/api/v1/platform/templates/${ID}`, undefined],
  ]);
});

it("unlinks instead of uninstalling when asked to keep copies", async () => {
  await show();
  await click(button("Delete template", container));
  const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  await click(button("Unlink instead (keep copies)", dialog));
  await waitForUi(() => expect(document.body.querySelector('[data-testid="location"]')?.textContent).toBe("/admin/platform/templates"));
  expect(writes().at(-1)).toEqual(["DELETE", `/api/v1/platform/templates/${ID}`, { unlink: true }]);
});
