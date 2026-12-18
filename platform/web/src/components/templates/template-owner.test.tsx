// @vitest-environment jsdom
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { PermissionIdentityProvider } from "@/lib/permissions";
import { CredentialsPage } from "@/pages/CredentialsPage";
import { McpServersPage } from "@/pages/McpServersPage";
import { ProfilesPage } from "@/pages/ProfilesPage";
import { DefaultModelDialog, ModelDefaultsSection } from "@/components/models/model-defaults";
import { ApiError } from "@/api";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "operator" as "operator" | "owner" }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({ useActiveUniverse: () => ({ universe: { id: "universe", lightspeedUniverseId: "universe", role: mocks.role, actions: [...universeActions([mocks.role])], handle: "test", name: "Test" }, handle: "test", isLoading: false }) }));

const owned = (kind: string, resourceId: string) => ({ kind, resourceId, path: "", owner: "template", templateId: "t-starter", templateHandle: "starter", templateDisplayName: "Starter kit" });
const documentOwned = (kind: string, resourceId: string) => ({
  kind, resourceId, path: "", owner: "document", templateId: "t-document", templateHandle: "universe-document:universe", templateDisplayName: null,
});
const server = (serverId: string, authPolicy = "none") => ({
  serverId, displayName: null, serverUrl: `https://${serverId}.example/mcp`, defaultServerLabel: serverId, execution: "runtime", exposure: "inject",
  approval: "never", allowPrivateNetwork: false, revision: 1, authPolicy: { type: authPolicy }, status: "active", allowedTools: null, createdAtMs: 1, updatedAtMs: 1,
});
const credential = (credentialId: string) => ({
  credentialId, providerId: "static", providerKind: "staticToken", displayName: credentialId, status: "active", exposure: "brokered",
  createdBy: { kind: "local" }, hasSecret: true, hasRefreshToken: false, leaseCount: 0, createdAtMs: 1, updatedAtMs: 1,
});
const model = { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-opus-5" };
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.role = "operator";
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (method !== "GET") throw new Error(`Unexpected request: ${method} ${path}`);
    if (path === "/api/v1/platform/universes/universe/templates") {
      return { templates: [], resources: [owned("mcpServer", "docs"), owned("profile", "starter"), owned("credential", "tracker"), owned("modelDefault", "agentRun")] };
    }
    if (path.endsWith("/mcp-servers")) return [server("docs", "requiredOAuth"), server("local")];
    if (path.endsWith("/credentials")) return [];
    if (path.endsWith("/workspaces")) return [];
    if (path.endsWith("/vaults")) return { vaults: [] };
    if (path.endsWith("/profiles")) return [{ profileId: "starter", displayName: "Starter", revision: 1 }, { profileId: "mine", displayName: "Mine", revision: 1 }];
    if (path.endsWith("/profiles/starter")) return { profileId: "starter", displayName: "Starter", revision: 1, config: {} };
    if (path.endsWith("/profiles/mine")) return { profileId: "mine", displayName: "Mine", revision: 1, config: {} };
    if (path.endsWith("/secrets")) return { providers: [], credentials: [credential("tracker"), credential("own")] };
    if (path.endsWith("/integrations/github")) return { apps: [], credentials: [] };
    if (path.endsWith("/models/defaults")) return { revision: 1, agentRun: model, speechToText: null };
    if (path.endsWith("/models")) return { models: [], providers: [], apiKinds: [] };
    return {};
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

async function show(element: ReactNode, path = "/", platformAdmin = false) {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={platformAdmin}>
      <MemoryRouter initialEntries={[path]}>{element}</MemoryRouter>
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  await waitForUi(() => expect(client.isFetching()).toBe(0));
}
const badges = () => [...document.body.querySelectorAll("[data-slot=badge]")].filter((node) => node.textContent?.startsWith("Managed by template"));
const buttons = (scope: ParentNode) => [...scope.querySelectorAll<HTMLButtonElement>("button")].map((node) => node.textContent?.trim());
async function click(target: HTMLElement | null | undefined) {
  expect(target).toBeTruthy();
  await act(async () => target!.click());
  await waitForUi(() => expect(client.isFetching()).toBe(0));
}

it("shows a managed MCP server read-only, linked to its template, and keeps sign-in", async () => {
  await show(<McpServersPage />);
  const rows = [...container.querySelectorAll("tbody tr")];
  expect(rows.map((row) => [...row.querySelectorAll("[data-slot=badge]")].some((node) => node.textContent === "Managed by template Starter kit"))).toEqual([true, false]);
  // Only universe administrators can open the Library. An
  // operator who cannot manage templates is told the template's name, not
  // sent to a page they cannot open.
  expect(badges()[0]?.getAttribute("href")).toBeNull();
  await click(rows[0]!.querySelector<HTMLElement>("td"));
  const details = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  expect(details.textContent).toContain("Managed by template Starter kitChange it in the template.");
  expect(buttons(details)).toContain("Connect");
  expect(buttons(details)).not.toContain("Edit server");
  expect(buttons(details)).not.toContain("Delete server");
});

it("names the universe document, without a link, for an MCP server it manages", async () => {
  mocks.role = "owner";
  const reads = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method: string, path: string, body?: unknown) =>
    path === "/api/v1/platform/universes/universe/templates" ? { templates: [], resources: [documentOwned("mcpServer", "docs")] } : reads(method, path, body));
  await show(<McpServersPage />, "/", true);
  const badge = [...container.querySelectorAll("tbody tr")][0]!.querySelector<HTMLElement>("[data-slot=badge]")!;
  expect(badge.textContent).toBe("Managed by the universe document");
  expect(badge.getAttribute("title")).toBe("Managed by the universe document. Change it in the document.");
  expect(badge.getAttribute("href")).toBeNull();
  await click([...container.querySelectorAll("tbody tr")][0]!.querySelector<HTMLElement>("td"));
  const details = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  expect(details.textContent).toContain("Managed by the universe document.Change it in the document.");
  expect(details.textContent).not.toContain("universe-document:");
  expect(details.querySelector("a[href*='templates']")).toBeNull();
  expect(buttons(details)).not.toContain("Edit server");
});

it("keeps edit and delete for an MCP server no template manages", async () => {
  await show(<McpServersPage />);
  await click([...container.querySelectorAll("tbody tr")][1]!.querySelector<HTMLElement>("td"));
  const details = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  expect(details.textContent).not.toContain("Managed by template");
  expect(buttons(details)).toEqual(expect.arrayContaining(["Edit server", "Delete server"]));
});

it("links to the universe's Library for its owner", async () => {
  mocks.role = "owner";
  await show(<McpServersPage />);
  await waitForUi(() => expect(badges()).toHaveLength(1));
  expect(badges()[0]!.getAttribute("href")).toBe("/u/test/settings/library");
  await click([...container.querySelectorAll("tbody tr")][0]!.querySelector<HTMLElement>("td"));
  const note = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  expect([...note.querySelectorAll("a")].find((link) => link.textContent === "Starter kit")?.getAttribute("href")).toBe("/u/test/settings/library");
});

it("names the template without a link in the note for someone who cannot open its page", async () => {
  await show(<McpServersPage />);
  await click([...container.querySelectorAll("tbody tr")][0]!.querySelector<HTMLElement>("td"));
  const details = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  expect(details.textContent).toContain("Managed by template Starter kit");
  expect([...details.querySelectorAll("a")].some((link) => link.textContent === "Starter kit")).toBe(false);
});

it("links the template's admin page for someone who manages templates", async () => {
  await show(<CredentialsPage />, "/", true);
  await waitForUi(() => expect(badges()).toHaveLength(1));
  expect(badges()[0]!.getAttribute("href")).toBe("/admin/platform/templates/starter");
});

async function openProfileActions() {
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Profile actions"]'));
  return waitForUi(() => {
    const items = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')];
    expect(items.length).toBeGreaterThan(0);
    return items;
  });
}

it("shows a managed profile read-only and offers to copy it as a new profile", async () => {
  await show(<Routes><Route path="/u/test/profiles/:profileId?" element={<ProfilesPage />} /></Routes>, "/u/test/profiles/starter");
  await waitForUi(() => expect(container.textContent).toContain("Managed by template Starter kitChange it in the template."));
  // In the list, a managed profile carries a compact mark naming its template, not a line of its own.
  const items = [...container.querySelectorAll("ul > li")];
  const item = (name: string) => items.find((node) => node.textContent?.includes(name))!;
  expect(item("Starter").querySelector('[data-meta-item="managed"]')?.getAttribute("aria-label")).toBe("Managed by template Starter kit");
  expect(item("Mine").querySelector('[data-meta-item="managed"]')).toBeNull();
  expect(container.querySelector<HTMLInputElement>("#profile-display-name")?.readOnly).toBe(true);
  expect(container.querySelector("[data-header-tools] [data-save-state]")).toBeNull();
  expect(container.textContent).not.toContain("Read only — you can view this profile");
  const actions = await openProfileActions();
  expect(actions.map((item) => item.textContent)).toEqual(["Copy as new profile", "Help"]);
  await click(actions.find((item) => item.textContent === "Copy as new profile"));
  await waitForUi(() => {
    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]');
    expect(dialog?.textContent).toContain("New profile");
    expect(dialog?.textContent).toContain("Copies Starter");
  });
});

it("keeps a profile no template manages editable", async () => {
  await show(<Routes><Route path="/u/test/profiles/:profileId?" element={<ProfilesPage />} /></Routes>, "/u/test/profiles/mine");
  await waitForUi(() => expect(container.querySelector("#profile-display-name")).toBeTruthy());
  expect(container.querySelector<HTMLInputElement>("#profile-display-name")?.readOnly).toBe(false);
  expect(container.textContent).not.toContain("Managed by template Starter kitChange it");
  const actions = await openProfileActions();
  expect(actions.map((item) => item.textContent)).toEqual(["Copy as new profile", "Help", "Delete profile"]);
});

it("keeps setting a managed credential's value but offers no revoke", async () => {
  await show(<CredentialsPage />);
  await waitForUi(() => expect(badges().map((node) => node.textContent)).toEqual(["Managed by template Starter kit"]));
  const row = [...container.querySelectorAll("tbody tr")].find((node) => node.textContent?.includes("tracker"))!;
  expect(row.textContent).toContain("Managed by template Starter kit");
  // Its details keep the value action and leave out revoking.
  await click(row.querySelector<HTMLElement>('[aria-label^="Details for"]'));
  const dialog = () => [...document.body.querySelectorAll<HTMLElement>('[role="dialog"]')].at(-1)!;
  expect(buttons(dialog())).toContain("Replace value");
  expect(buttons(dialog())).not.toContain("Revoke credential");
  await click([...dialog().querySelectorAll<HTMLElement>("button")].find((node) => node.textContent?.trim() === "Close"));
  await waitForUi(() => expect(document.body.querySelector('[role="dialog"]')).toBeNull());
  const own = [...container.querySelectorAll("tbody tr")].find((node) => node.textContent?.includes("own"))!;
  await click(own.querySelector<HTMLElement>('[aria-label^="Details for"]'));
  expect(buttons(dialog())).toContain("Revoke credential");
});

it("offers no change or clear for a managed model default slot", async () => {
  await show(<ModelDefaultsSection universeId="universe" writable onEdit={() => {}} />);
  const agentRun = container.querySelector<HTMLElement>('[aria-label="Agent runs"]')!;
  expect(agentRun.textContent).toContain("Managed by template Starter kit");
  expect(buttons(agentRun)).toEqual([]);
  const speech = container.querySelector<HTMLElement>('[aria-label="Speech-to-text"]')!;
  expect(speech.textContent).not.toContain("Managed by template");
  expect(buttons(speech)).toEqual(["Choose model"]);
  await act(async () => root.render(
    <QueryClientProvider client={client}><MemoryRouter>
      <DefaultModelDialog universeId="universe" initial={{ revision: 1, agentRun: model, speechToText: null }} slot="agentRun" onClose={() => {}} />
    </MemoryRouter></QueryClientProvider>,
  ));
  await waitForUi(() => expect(document.body.querySelector('[role="dialog"]')?.textContent).toContain("Managed by template Starter kitChange it in the template."));
});

it("names the template when the Platform refuses a write to a managed slot, instead of asking to reload", async () => {
  const refusal = "Model default agentRun is managed by the template starter; change it in the template.";
  const reads = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method: string, path: string, body?: unknown) => {
    if (method === "PUT") throw new ApiError(409, { error: refusal, code: "managedByTemplate", templateId: "t-starter", templateHandle: "starter" });
    if (path === "/api/v1/platform/universes/universe/templates") return { templates: [], resources: [] };
    return reads(method, path, body);
  });
  await show(<DefaultModelDialog universeId="universe" initial={{ revision: 1, agentRun: model, speechToText: null }} slot="agentRun" onClose={() => {}} />);
  const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  await act(async () => [...dialog.querySelectorAll("button")].find((node) => node.textContent === "Save default")!.click());
  await waitForUi(() => expect(dialog.querySelector('[role="alert"]')?.textContent).toBe(refusal));
  expect(buttons(dialog)).not.toContain("Reload saved default");
});
