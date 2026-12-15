// @vitest-environment jsdom
import { act } from "react";
import { effectiveFeatures, universeActions } from "@lightspeed-ai/platform-shared";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ApiError, type Universe } from "@/api";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { UniverseLibraryPage } from "@/pages/UniverseLibraryPage";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const universe: Universe = {
  id: "platform-id", organizationId: "team", lightspeedUniverseId: "core-id", name: "Factory", handle: "factory",
  status: "active", createdAt: "2026-01-01T00:00:00Z", role: "owner", actions: [...universeActions(["owner"])], features: effectiveFeatures({}),
};
const TEMPLATES = "/api/v1/platform/universes/platform-id/templates";
type Choice = { template: string; takeOver?: boolean };
type Put = { templates: Choice[]; unlink?: string[]; dryRun?: boolean };
const applied = (templateId: string, handle: string, mode: string, overrides: Record<string, unknown> = {}) => ({
  universeId: "platform-id", universeHandle: "factory", organizationId: "team", templateId, templateHandle: handle, mode, takeOver: false, starter: false,
  status: "applied", upToDate: true, appliedAt: "2026-08-14T10:05:00.000Z", nextAttemptAt: null, attempts: 1, report: null, ...overrides,
});
/// The offered templates the universe linked.
let chosen: Choice[];
/// The Platform's refusal of the next save, if any.
let refusal: string | null;
const DOCUMENT = "/api/v1/platform/universes/platform-id/document";
/// The universe's stored document, if it has one, and whether it is a starter.
let universeDocument: { starter: boolean } | null;
const documentRead = () => universeDocument ? {
  document: {
    content: { credentials: [{ credentialId: "tracker" }], modelDefaults: {}, mcpServers: [{ serverId: "docs" }, { serverId: "wiki" }] },
    starter: universeDocument.starter, contentHash: "h", updatedAt: "2026-08-14T10:00:00.000Z",
  },
  link: applied("t-document", "universe-document:platform-id", "required", {
    takeOver: true, starter: universeDocument.starter, ...(universeDocument.starter ? { status: "copied" } : {}),
  }),
} : { document: null, link: null };
/// Offered templates: id, handle, name, whether each is handed out as a copy, and its tags.
let offered: Array<[string, string, string | null, boolean, string[]]>;
const SENTRY_ENTRIES = [{ kind: "credential", resourceId: "sentry-token" }, { kind: "mcpServer", resourceId: "sentry" }, { kind: "profile", resourceId: "triage" }, { kind: "vault", resourceId: "error-keys" }];
const entries = () => [
  { templateId: "t-starter", handle: "starter", displayName: "Starter kit", description: "The basics.", tags: [], metadata: {}, mode: "required", scope: "organization", linked: true, takeOver: false, starter: false,
    entries: [{ kind: "modelDefault", resourceId: "agentRun" }, { kind: "mcpServer", resourceId: "docs" }],
    link: applied("t-starter", "starter", "required", {
      status: "incomplete",
      report: { hash: "x", startedAt: "2026-08-14T10:05:00.000Z", finishedAt: "2026-08-14T10:05:01.000Z", entries: [{ kind: "mcpServer", resourceId: "docs", outcome: "skipped", heldByTemplate: null }] },
    }) },
  { templateId: "t-notes", handle: "notes", displayName: "Notes", description: null, tags: [], metadata: {}, mode: "required", scope: "personalOrganizations", linked: true, takeOver: false, starter: true,
    entries: [{ kind: "workspace", resourceId: "notes" }],
    link: applied("t-notes", "notes", "required", { starter: true, status: "copied" }) },
  ...offered.map(([templateId, handle, displayName, starter, tags]) => {
    const choice = chosen.find((entry) => entry.template === templateId);
    return { templateId, handle, displayName, description: handle === "sentry" ? "Error tracking: issues, events and releases." : null, tags,
      metadata: handle === "sentry" ? { icon: "risk-management", iconColor: "red" } : handle === "prompts" ? { icon: "no-such-picture" } : {}, mode: "offered", scope: "deployment", linked: Boolean(choice),
      takeOver: choice?.takeOver ?? false, starter,
      entries: handle === "sentry" ? SENTRY_ENTRIES : [{ kind: "profile", resourceId: handle }],
      link: choice ? applied(templateId, handle, "offered", { takeOver: choice.takeOver ?? false, starter, ...(starter ? { status: "copied" } : {}) }) : null };
  }),
];
const plan = (templates: Choice[]) => {
  const added = templates.filter((entry) => !chosen.some((previous) => previous.template === entry.template));
  const removed = chosen.filter((entry) => !templates.some((next) => next.template === entry.template));
  const changed = templates.filter((entry) => chosen.some((previous) => previous.template === entry.template && Boolean(previous.takeOver) !== Boolean(entry.takeOver)));
  return [
    ...added.map((entry) => ({ universeId: "platform-id", handle: "factory", organizationId: "team", templateId: entry.template, templateHandle: entry.template.slice(2),
      link: entry.template === "t-prompts" ? "copied" : "added",
      entries: entry.template === "t-prompts"
        ? [{ kind: "profile", resourceId: "writer", action: "create" }, { kind: "profile", resourceId: "triage", action: "present" }]
        : [
            ...(entry.template === "t-sentry" ? [{ kind: "mcpServer", resourceId: "sentry", action: entry.takeOver ? "takeOver" : "skip", heldByTemplate: null }] : []),
            { kind: "profile", resourceId: "triage", action: "create" },
          ],
      dependents: [], missingVaults: entry.template === "t-sentry" ? ["error-keys"] : [] })),
    ...changed.map((entry) => ({ universeId: "platform-id", handle: "factory", organizationId: "team", templateId: entry.template, templateHandle: entry.template.slice(2), link: "kept",
      entries: [{ kind: "profile", resourceId: "triage", action: entry.takeOver ? "takeOver" : "skip", heldByTemplate: null }], dependents: [], missingVaults: [] })),
    ...removed.map((entry) => ({ universeId: "platform-id", handle: "factory", organizationId: "team", templateId: entry.template, templateHandle: entry.template.slice(2), link: "removed",
      entries: [{ kind: "mcpServer", resourceId: "sentry", action: "remove" }, { kind: "workspace", resourceId: "team-docs", action: "remove" }, { kind: "workspace", resourceId: "notes", action: "release" }],
      dependents: [{ kind: "profile", resourceId: "mine", dependsOn: { kind: "mcpServer", resourceId: "sentry" } }], missingVaults: [] })),
  ];
};
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  chosen = [{ template: "t-runbooks" }];
  offered = [["t-sentry", "sentry", "Sentry", false, ["mcp"]], ["t-runbooks", "runbooks", null, false, []], ["t-prompts", "prompts", "Prompts", true, []]];
  refusal = null;
  universeDocument = null;
  mocks.api.mockReset().mockImplementation(async (method: string, path: string, body?: Put) => {
    if (method === "GET" && path === "/api/ui/universes") return [universe];
    if (method === "GET" && path === "/api/v1/platform/universes/platform-id/environment-providers") return { providers: [], sync: { status: "synced", error: null } };
    if (method === "GET" && path === "/api/v1/platform/universes/platform-id/vaults") return { vaults: [] };
    if (method === "GET" && path === TEMPLATES) return { templates: entries(), resources: [] };
    if (method === "PUT" && path === TEMPLATES) {
      const changes = plan(body!.templates);
      if (body!.dryRun) return { templates: entries(), changes };
      if (refusal) throw new ApiError(400, { error: refusal });
      chosen = body!.templates;
      return { templates: entries(), changes };
    }
    if (method === "POST" && path === `${TEMPLATES}/apply`) return { templates: entries() };
    if (method === "GET" && path === DOCUMENT) return documentRead();
    if (method === "DELETE" && path === DOCUMENT) {
      const unlink = (body as { unlink?: boolean } | undefined)?.unlink === true;
      const result = { plan: { universeId: "platform-id", handle: "factory", organizationId: "team", templateId: "t-document", templateHandle: "universe-document:platform-id",
        link: unlink ? "unlinked" : "removed", entries: unlink ? [] : [{ kind: "mcpServer", resourceId: "docs", action: "remove" }], dependents: [], missingVaults: [] } };
      if (!(body as { dryRun?: boolean } | undefined)?.dryRun) universeDocument = null;
      return result;
    }
    if (method === "GET") return [];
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

async function show(platformAdmin = false) {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={platformAdmin}>
      <MemoryRouter initialEntries={["/u/factory/settings/library"]}>
        <Routes><Route path="/u/:handle/settings/library" element={<UniverseLibraryPage />} /></Routes>
      </MemoryRouter>
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  await waitForUi(() => expect(container.querySelector('[aria-label="Installed templates"]')).toBeTruthy());
}
const rows = () => [...container.querySelectorAll<HTMLElement>('[aria-label="Installed templates"] tbody tr')];
const rowName = (row: Element) => row.querySelector("td .font-medium")?.textContent;
const row = (name: string) => rows().find((item) => rowName(item) === name);
const cards = () => [...container.querySelectorAll<HTMLElement>('[aria-label="Offered templates"] > li')];
const cardName = (card: Element) => card.querySelector("[data-template-name]")?.textContent;
const card = (name: string) => cards().find((item) => cardName(item) === name);
const button = (label: string, scope: ParentNode) => [...scope.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.trim() === label);
const dialog = () => document.body.querySelector<HTMLElement>('[role="dialog"]');
async function click(target: HTMLElement | null | undefined) {
  expect(target).toBeTruthy();
  await act(async () => target!.click());
  await waitForUi(() => expect(client.isFetching() + client.isMutating()).toBe(0));
}
async function details(name: string) {
  await click(row(name)!.querySelector<HTMLElement>(`[aria-label="Details for ${name}"]`));
  await waitForUi(() => expect(dialog()?.textContent).toContain(name));
  return dialog()!;
}
const writes = () => mocks.api.mock.calls.filter(([method]) => method !== "GET").map(([method, path, body]) => [method, path, body]);

it("lists what the universe has, required ones first, and the offered templates it has not installed as cards", async () => {
  await show();
  expect(rows().map(rowName)).toEqual(["Starter kit", "Notes", "runbooks"]);
  expect(cards().map(cardName)).toEqual(["Sentry", "Prompts"]);
  const required = row("Starter kit")!;
  expect(required.textContent).toContain("Required for this organization");
  expect(required.querySelector("[data-slot=badge]")?.textContent).toBe("Incomplete");
  const copied = row("Notes")!;
  expect(copied.textContent).toContain("Starter copy");
  expect(copied.textContent).toContain("Copied for personal organizations");
  expect(copied.querySelector("[data-slot=badge]")?.textContent).toBe("Copied");
  // Each offered template says what it adds and how it comes in.
  const sentry = card("Sentry")!;
  expect(sentry.textContent).toContain("Error tracking: issues, events and releases.");
  expect(sentry.textContent).toContain("Managed");
  expect(sentry.textContent).toContain("1 MCP server · 1 profile · 1 credential · 1 shared vault");
  expect(sentry.querySelector("[data-universe-icon]")).not.toBeNull();
  expect(button("Install", sentry)).toBeTruthy();
  // An offered starter is added as a copy, never installed.
  expect(card("Prompts")!.textContent).toContain("Starter copy");
  expect(button("Add copy", card("Prompts")!)).toBeTruthy();
  expect(button("Install", card("Prompts")!)).toBeUndefined();
  // Updates are automatic: there is no button to apply everything.
  expect(button("Apply now", container)).toBeUndefined();
  // Only Platform Admins are sent to the template pages.
  expect(container.querySelector('a[href^="/admin/"]')).toBeNull();
});

it("draws a template with the illustration and tint its metadata names, else the default", async () => {
  await show();
  expect(card("Sentry")!.querySelector("[data-universe-icon]")?.getAttribute("data-universe-icon")).toBe("risk-management");
  expect(card("Sentry")!.querySelector("[data-universe-icon-tint]")?.getAttribute("data-universe-icon-tint")).toBe("red");
  // An unknown name, or none, draws the default illustration, untinted.
  expect(card("Prompts")!.querySelector("[data-universe-icon]")?.getAttribute("data-universe-icon")).toBe("layers");
  expect(card("Prompts")!.querySelector("[data-universe-icon-tint]")).toBeNull();
});

it("installs an offered template in a dialog that shows what it changes, choosing takeover there", async () => {
  await show();
  await click(button("Install", card("Sentry")!));
  expect(dialog()?.querySelector("h2")?.textContent).toBe("Install Sentry");
  expect(dialog()?.textContent).toContain("read-only in Factory, kept equal to the template as it changes, and removed when it is uninstalled");
  expect(dialog()?.textContent).toContain("Will skip: MCP server sentry");
  await click(dialog()!.querySelector<HTMLElement>('[role="checkbox"]'));
  expect(dialog()?.textContent).toContain("Will take over: MCP server sentry (the existing one will be replaced)");
  expect(dialog()?.textContent).toContain("Will create: Profile triage");
  expect(dialog()?.textContent).toContain("Missing shared vault: error-keys.");
  expect(writes()).toEqual([
    ["PUT", TEMPLATES, { templates: [{ template: "t-runbooks" }, { template: "t-sentry" }], dryRun: true }],
    ["PUT", TEMPLATES, { templates: [{ template: "t-runbooks" }, { template: "t-sentry", takeOver: true }], dryRun: true }],
  ]);
  await click(button("Install", dialog()!));
  expect(writes().at(-1)).toEqual(["PUT", TEMPLATES, { templates: [{ template: "t-runbooks" }, { template: "t-sentry", takeOver: true }] }]);
  await waitForUi(() => expect(dialog()).toBeNull());
  expect(row("Sentry")).toBeTruthy();
  expect(card("Sentry")).toBeUndefined();
});

it("shows an installed template's details: where it comes from, what it adds and what can be done", async () => {
  await show();
  const sheet = await details("runbooks");
  expect(sheet.textContent).toContain("Installed by an Owner");
  expect(sheet.querySelector('[aria-label="What it adds"]')?.textContent).toBe("Profilerunbooks");
  expect(button("Uninstall", sheet)).toBeTruthy();
  expect(button("Apply again", sheet)).toBeTruthy();
  expect(sheet.querySelector('[role="switch"]')).not.toBeNull();
  // A required template can be applied again, never uninstalled or changed here.
  await click(sheet.querySelector<HTMLElement>('[aria-label="Close"]') ?? button("Close", sheet));
  const required = await details("Starter kit");
  expect(button("Uninstall", required)).toBeUndefined();
  expect(required.querySelector('[role="switch"]')).toBeNull();
  expect(required.textContent).toContain("The last apply did not finish");
  expect(required.textContent).toContain("One entry was skipped or failed: docs.");
});

it("uninstalls after listing what is removed and what depends on it, and keeps the change when the save is refused", async () => {
  refusal = "runbooks is not offered to factory";
  await show();
  await click(button("Uninstall", await details("runbooks")));
  expect(dialog()?.textContent).toContain("Uninstall runbooks?");
  expect(dialog()?.textContent).toContain("Uninstalling removes what the template manages");
  expect(dialog()?.textContent).toContain("Will remove: MCP server sentry");
  expect(dialog()?.textContent).toContain("Will remove: Workspace team-docs");
  expect(dialog()?.textContent).toContain("Will release: Workspace notes");
  expect(dialog()?.querySelector('[aria-label="Dependents"]')?.textContent).toBe("Profile mine, which uses MCP server sentry");
  await click(button("Uninstall", dialog()!));
  expect(writes().at(-1)).toEqual(["PUT", TEMPLATES, { templates: [] }]);
  expect(dialog()?.querySelector('[role="alert"]')?.textContent).toBe(refusal);
  await click(button("Cancel", dialog()!));
  await waitForUi(() => expect(dialog()).toBeNull());
  expect(chosen).toEqual([{ template: "t-runbooks" }]);
});

it("unlinks instead of uninstalling when asked to keep editable copies", async () => {
  await show();
  await click(button("Uninstall", await details("runbooks")));
  await click(button("Keep as editable copies", dialog()!));
  expect(writes()).toEqual([
    ["PUT", TEMPLATES, { templates: [], dryRun: true }],
    ["PUT", TEMPLATES, { templates: [], unlink: ["t-runbooks"] }],
  ]);
  await waitForUi(() => expect(dialog()).toBeNull());
  expect(button("Install", card("runbooks")!)).toBeTruthy();
});

it("offers taking over only when the plan skips something the universe already has", async () => {
  offered = [...offered, ["t-jira", "jira", "Jira", false, []]];
  await show();
  await click(button("Install", card("Jira")!));
  expect(dialog()?.textContent).toContain("Will create: Profile triage");
  expect(dialog()?.textContent).not.toContain("Will skip");
  expect(dialog()?.querySelector('[role="checkbox"]')).toBeNull();
});

it("adds an offered starter as a copy, then adds it again to get what is missing", async () => {
  await show();
  await click(button("Add copy", card("Prompts")!));
  expect(dialog()?.querySelector("h2")?.textContent).toBe("Add a copy of Prompts");
  expect(dialog()?.textContent).toContain("the copies are Factory's own to change");
  expect(dialog()?.querySelector('[role="checkbox"]')).toBeNull();
  expect(dialog()?.textContent).toContain("Copy prompts · 1 to create, 1 already present");
  expect(dialog()?.textContent).toContain("Already present: Profile triage (left as it is)");
  await click(button("Add copy", dialog()!));
  expect(writes().at(-1)).toEqual(["PUT", TEMPLATES, { templates: [{ template: "t-runbooks" }, { template: "t-prompts" }] }]);
  await waitForUi(() => expect(dialog()).toBeNull());
  expect(row("Prompts")!.querySelector("[data-slot=badge]")?.textContent).toBe("Copied");
  const sheet = await details("Prompts");
  expect(button("Uninstall", sheet)).toBeUndefined();
  await click(button("Add again", sheet));
  expect(writes().at(-1)).toEqual(["POST", `${TEMPLATES}/apply`, { template: "t-prompts" }]);
});

it("retries a template whose last apply did not finish, from its row", async () => {
  await show();
  expect(button("Retry", row("runbooks")!)).toBeUndefined();
  await click(button("Retry", row("Starter kit")!));
  expect(writes()).toEqual([["POST", `${TEMPLATES}/apply`, { template: "t-starter" }]]);
  expect(dialog()).toBeNull();
});

it("changes whether an installed template takes over existing resources, after showing the plan", async () => {
  await show();
  await click((await details("runbooks")).querySelector<HTMLElement>('[role="switch"]'));
  expect(dialog()?.querySelector("h2")?.textContent).toBe("Change how runbooks installs");
  expect(dialog()?.textContent).toContain("Will take over: Profile triage");
  await click(button("Confirm", dialog()!));
  expect(writes()).toEqual([
    ["PUT", TEMPLATES, { templates: [{ template: "t-runbooks", takeOver: true }], dryRun: true }],
    ["PUT", TEMPLATES, { templates: [{ template: "t-runbooks", takeOver: true }] }],
  ]);
});

it("applies an installed template again from its details", async () => {
  await show();
  await click(button("Apply again", await details("runbooks")));
  expect(writes()).toEqual([["POST", `${TEMPLATES}/apply`, { template: "t-runbooks" }]]);
});

it("filters the offered templates by tag, and searches them once there are many", async () => {
  offered = [...offered, ["t-jira", "jira", "Jira", false, ["tracking"]], ["t-linear", "linear", "Linear", false, ["tracking"]]];
  await show();
  expect(container.querySelector('[aria-label="Search templates"]')).toBeNull();
  const tag = (name: string) => button(name, container.querySelector('[aria-label="Filter by tag"]')!);
  await click(tag("tracking"));
  expect(cards().map(cardName)).toEqual(["Jira", "Linear"]);
  await click(tag("All"));
  offered = [...offered, ...["a", "b", "c"].map((id): [string, string, string, boolean, string[]] => [`t-${id}`, id, `Kit ${id}`, false, []])];
  await act(async () => { await client.invalidateQueries(); });
  await waitForUi(() => expect(cards()).toHaveLength(7));
  const search = container.querySelector<HTMLInputElement>('[aria-label="Search templates"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(search, "error tracking");
    search.dispatchEvent(new Event("input", { bubbles: true }));
  });
  expect(cards().map(cardName)).toEqual(["Sentry"]);
});

it("links each template to its page for a Platform Admin", async () => {
  await show(true);
  expect((await details("Starter kit")).querySelector("a")?.getAttribute("href")).toBe("/admin/platform/templates/starter");
  expect(container.querySelector("a[href='/admin/platform/templates']")?.textContent).toBe("Templates");
  expect(container.querySelector("a[href='/admin/platform/environment-providers']")?.textContent).toBe("Environment providers");
});

it("lists no universe document when the universe has none", async () => {
  await show();
  expect(row("Universe document")).toBeUndefined();
});

it("shows the universe document read-only, first, with its status and what it manages", async () => {
  universeDocument = { starter: false };
  await show();
  await waitForUi(() => expect(row("Universe document")).toBeTruthy());
  expect(rows().map(rowName)[0]).toBe("Universe document");
  expect(row("Universe document")!.querySelector("[data-slot=badge]")?.textContent).toBe("Applied");
  const sheet = await details("Universe document");
  expect(sheet.querySelector('[aria-label="What it manages"]')?.textContent).toBe("MCP serversdocs, wikiCredentialtracker");
  expect(sheet.textContent).not.toContain("universe-document:");
  expect(button("Stop managing", sheet)).toBeTruthy();
});

it("stops the document managing after showing what it would remove, uninstalling by default", async () => {
  universeDocument = { starter: false };
  await show();
  await waitForUi(() => expect(row("Universe document")).toBeTruthy());
  await click(button("Stop managing", await details("Universe document")));
  expect(dialog()?.textContent).toContain("Uninstall the universe document");
  expect(dialog()?.textContent).toContain("Will remove: MCP server docs");
  expect(dialog()?.textContent).not.toContain("universe-document:");
  await click(button("Uninstall", dialog()!));
  expect(writes()).toEqual([
    ["DELETE", DOCUMENT, { dryRun: true }],
    ["DELETE", DOCUMENT, undefined],
  ]);
  await waitForUi(() => expect(dialog()).toBeNull());
  await waitForUi(() => expect(row("Universe document")).toBeUndefined());
});

it("keeps what the document manages as editable copies when asked", async () => {
  universeDocument = { starter: false };
  await show();
  await waitForUi(() => expect(row("Universe document")).toBeTruthy());
  await click(button("Stop managing", await details("Universe document")));
  await click(button("Keep as editable copies", dialog()!));
  expect(writes().at(-1)).toEqual(["DELETE", DOCUMENT, { unlink: true }]);
  await waitForUi(() => expect(dialog()).toBeNull());
});

it("offers nothing to stop for a starter document, which is the universe's own", async () => {
  universeDocument = { starter: true };
  await show();
  await waitForUi(() => expect(row("Universe document")).toBeTruthy());
  expect(row("Universe document")!.textContent).toContain("Starter copy");
  expect(row("Universe document")!.querySelector("[data-slot=badge]")?.textContent).toBe("Copied");
  expect(button("Stop managing", await details("Universe document"))).toBeUndefined();
});

it("explains where templates come from when none reaches the universe", async () => {
  mocks.api.mockImplementation(async (method: string, path: string) => {
    if (method === "GET" && path === "/api/ui/universes") return [universe];
    if (method === "GET" && path === "/api/v1/platform/universes/platform-id/environment-providers") return { providers: [], sync: { status: "synced", error: null } };
    if (method === "GET" && path === TEMPLATES) return { templates: [], resources: [] };
    if (method === "GET" && path === DOCUMENT) return { document: null, link: null };
    if (method === "GET" && path === "/api/v1/platform/universes/platform-id/vaults") return { vaults: [] };
    return [];
  });
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}>
      <MemoryRouter initialEntries={["/u/factory/settings/library"]}>
        <Routes><Route path="/u/:handle/settings/library" element={<UniverseLibraryPage />} /></Routes>
      </MemoryRouter>
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  await waitForUi(() => expect(container.textContent).toContain("No templates yet"));
  expect(container.querySelector('[aria-label="Installed templates"]')).toBeNull();
  expect(container.querySelector('[aria-label="Offered templates"]')).toBeNull();
});
