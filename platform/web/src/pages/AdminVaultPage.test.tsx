// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ApiError } from "@/api";
import { AdminVaultPage } from "./AdminVaultPage";
import { selectOption } from "@/test/select-option";
import { waitForUi } from "@/test/wait-for-ui";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

const VAULT = "6c696768-7473-4065-8064-0000000000a1";
const BASE = `/api/ui/admin/vaults/${VAULT}`;
const RULES = `/api/v1/platform/vaults/${VAULT}/rules`;
const organizations = [
  { id: "org-research", name: "Research", handle: "research", personal: false },
  { id: "org-ada", name: "Ada", handle: "ada", personal: true },
];
type Rule = { scope: string; organization?: string; mode: string; position?: number };
const ruleView = (rule: Rule) => ({
  vaultId: VAULT, scope: rule.scope, organizationId: rule.organization ?? null,
  organizationHandle: organizations.find((entry) => entry.id === rule.organization)?.handle ?? null, mode: rule.mode, position: rule.position ?? 0,
});
const openai = {
  providerId: "openai", providerRowId: "model:openai", usableForModels: true, providerKind: "modelApiKey", displayName: "Team OpenAI",
  config: { type: "modelApiKey", endpoint: null }, hasSecret: true, status: "active", vault: VAULT, bindable: false, createdAtMs: 1, updatedAtMs: 1,
};
const credential = (credentialId: string, overrides: Record<string, unknown> = {}) => ({
  credentialId, providerId: "static", providerKind: "staticToken", displayName: `${credentialId} token`, status: "active", exposure: "brokered",
  audience: "https://tracker.example.com", createdBy: { kind: "local" }, hasSecret: true, hasRefreshToken: false, leaseCount: 0,
  vault: VAULT, createdAtMs: 1, updatedAtMs: 1, ...overrides,
});
let vault: Record<string, unknown>;
let providers: Record<string, unknown>[];
let credentials: ReturnType<typeof credential>[];
let githubApps: Record<string, unknown>[];
let rules: Rule[];
/// The Platform's refusal of the next rule change, if any.
let rulesRefusal: string | null;
/// What the runtime answers a vault deletion with, when it refuses.
let deletionRefusal: string | null;
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  vault = { vaultId: VAULT, handle: "team", displayName: "Team keys", universes: 2, createdAtMs: 1, updatedAtMs: 1 };
  providers = [openai];
  credentials = [credential("tracker"), credential("old", { status: "revoked" })];
  githubApps = [];
  rules = [{ scope: "deployment", mode: "required", position: 2 }, { scope: "organization", organization: "org-research", mode: "offered" }];
  rulesRefusal = null;
  deletionRefusal = null;
  mocks.api.mockReset().mockImplementation(async (method: string, path: string, body?: Record<string, unknown>) => {
    if (method === "GET" && path === "/api/ui/universes") return [];
    if (method === "GET" && path === "/api/v1/platform/organizations") return { organizations, canCreate: true };
    if (method === "GET" && path === RULES) return { vaultId: VAULT, rules: rules.map(ruleView) };
    if (method === "PUT" && path === RULES) {
      if (rulesRefusal) throw new ApiError(409, { error: rulesRefusal });
      rules = body!.rules as Rule[];
      const changes = [
        { universeId: "u-1", handle: "lab", organizationId: "org-ada", before: [], after: [VAULT] },
        { universeId: "u-2", handle: "notes", organizationId: "org-ada", before: [], after: [VAULT] },
      ];
      return { vaultId: VAULT, rules: rules.map(ruleView), changes };
    }
    if (method === "GET" && (path === "/api/ui/admin/vaults/team" || path === "/api/ui/admin/vaults/team-keys")) return vault;
    if (method === "GET" && path === `${BASE}/providers`) return providers;
    if (method === "GET" && path === `${BASE}/credentials`) return credentials;
    if (method === "GET" && path === `${BASE}/github`) return { apps: githubApps, credentials: [] };
    if (method === "PUT" && path === BASE) return (vault = { ...vault, ...body });
    if (method === "DELETE" && path === BASE) {
      if (deletionRefusal) throw new ApiError(409, { error: deletionRefusal });
      return { vaultId: VAULT, deleted: true };
    }
    if (method === "PUT" && path.startsWith(`${BASE}/providers/`)) {
      const saved = { ...openai, providerId: path.split("/").at(-1)!, providerRowId: `model:${path.split("/").at(-1)}`, displayName: body?.displayName ?? null, bindable: body?.bindable ?? false };
      providers = [...providers.filter((entry) => entry.providerRowId !== saved.providerRowId), saved];
      return saved;
    }
    if (method === "DELETE" && path.startsWith(`${BASE}/providers/`)) { providers = []; return openai; }
    if (method === "POST" && path === `${BASE}/credentials`) {
      const created = credential("new", { displayName: body?.displayName ?? null, exposure: body?.exposure, audience: body?.audience ?? null });
      credentials = [...credentials, created];
      return created;
    }
    if (method === "POST" && path.endsWith("/replace")) return credentials[0];
    if (method === "DELETE" && path.startsWith(`${BASE}/credentials/`)) {
      credentials = credentials.map((entry) => path.endsWith(`/${entry.credentialId}`) ? { ...entry, status: "revoked" } : entry);
      return credentials[0];
    }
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
    <QueryClientProvider client={client}><MemoryRouter initialEntries={["/admin/platform/vaults/team"]}>
      <Routes>
        <Route path="/admin/platform/vaults/:vault" element={<><AdminVaultPage /><Location /></>} />
        <Route path="*" element={<Location />} />
      </Routes>
    </MemoryRouter></QueryClientProvider>,
  ));
  await waitForUi(() => expect(container.textContent).not.toContain("Loading"));
}
const location = () => container.querySelector('[data-testid="location"]')?.textContent;
const settle = () => waitForUi(() => expect(client.isFetching() + client.isMutating()).toBe(0));
const buttonIn = (scope: ParentNode, label: string) => [...scope.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.trim() === label);
const button = (label: string) => buttonIn(document.body, label);
const dialog = () => [...document.querySelectorAll<HTMLElement>('[role="dialog"]')].at(-1)!;
const section = (title: string) => [...container.querySelectorAll<HTMLElement>("section")].find((node) => node.querySelector("h2")?.textContent === title)!;
const table = (label: string) => container.querySelector<HTMLElement>(`table[aria-label="${label}"]`);
async function click(target: HTMLElement | null | undefined) {
  expect(target).toBeTruthy();
  await act(async () => target!.click());
  await settle();
}
async function type(selector: string, value: string) {
  const node = document.querySelector<HTMLInputElement>(selector)!;
  expect(node).not.toBeNull();
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(node, value);
    node.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
async function submit() {
  await act(async () => dialog().querySelector("form")!.requestSubmit());
  await settle();
}
async function confirm(label: string) {
  const confirmation = document.body.querySelector<HTMLElement>('[role="alertdialog"]')!;
  await click(buttonIn(confirmation, label));
}
const writes = () => mocks.api.mock.calls.filter(([method]) => method !== "GET").map(([method, path, body]) => [method, path, body]);

it("shows the vault with its model providers, its credentials and who uses it", async () => {
  await show();
  expect(container.querySelector("h1")?.textContent).toBe("Team keys");
  expect(container.textContent).toContain("team · used by 2 universes");
  expect(table("Model providers")!.textContent).toContain("Team OpenAI");
  expect(table("GitHub Apps")).toBeNull();
  expect([...table("Vault credentials")!.querySelectorAll("thead th")].map((cell) => cell.textContent)).toEqual(["Credential", "Allowed URL", "Exposure", "Status", "Details"]);
  const rows = [...table("Vault credentials")!.querySelectorAll("tbody tr")].map((row) => row.textContent);
  // Revoked credentials stay out of the way until asked for.
  expect(rows).toHaveLength(1);
  expect(rows[0]).toContain("tracker token");
  expect(rows[0]).toContain("https://tracker.example.com");
  expect(rows[0]).toContain("Stays inside Lightspeed");
  // Rows open details; nothing acts from the row itself.
  expect(table("Vault credentials")!.querySelectorAll("tbody button")).toHaveLength(1);
  expect(container.querySelector("a[href='/admin/platform/vaults']")?.textContent).toContain("Vaults");
});

it("lists a GitHub App registered with the CLI, with nothing to configure it", async () => {
  githubApps = [{
    providerId: "github-app:7", providerKind: "gitHubApp", displayName: "Team App", hasSecret: true, status: "active",
    config: { type: "githubApp", appId: "7", apiBaseUrl: "https://api.github.com" }, createdAtMs: 1, updatedAtMs: 1,
  }];
  await show();
  await waitForUi(() => expect(table("GitHub Apps")).not.toBeNull());
  expect(table("GitHub Apps")!.textContent).toContain("Team App");
  expect(table("GitHub Apps")!.textContent).toContain("App ID 7 · 0 installations connected");
  expect(section("GitHub Apps").querySelectorAll("button")).toHaveLength(0);
});

it("adds an OpenAI key to the vault, kept from environments unless switched on", async () => {
  providers = [];
  await show();
  await click(buttonIn(section("Model providers"), "Add provider"));
  expect(dialog().textContent).toContain("Add a model provider to this vault.");
  await click([...dialog().querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.includes("OpenAI (API key)")));
  expect(dialog().textContent).toContain("Universes that use this vault and have no provider of their own");
  // Off unless the admin turns it on.
  expect(dialog().querySelector('[role="switch"]')?.getAttribute("aria-checked")).toBe("false");
  await type("#model-key-openai", "sk-team");
  await submit();
  expect(writes()).toEqual([["PUT", `${BASE}/providers/openai`, { secret: "sk-team", replace: false, endpoint: undefined, bindable: false }]]);
  expect(table("Model providers")!.textContent).toContain("OpenAI");
});

it("lets environments have a provider's key without asking for the key again", async () => {
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Team OpenAI"]'));
  expect(dialog().textContent).toContain("May not be given this key");
  // A vault has no model discovery of its own.
  expect(dialog().textContent).not.toContain("Available models");
  await click(button("Edit provider"));
  expect(dialog().querySelector<HTMLInputElement>("#model-key-openai")!.placeholder).toBe("Leave empty to keep the current key");
  await click(dialog().querySelector<HTMLElement>("#model-key-bindable"));
  await submit();
  expect(writes()).toEqual([["PUT", `${BASE}/providers/openai`, { replace: true, endpoint: undefined, displayName: "Team OpenAI", bindable: true }]]);
});

it("adds an OpenAI-compatible provider and removes a provider after confirming", async () => {
  await show();
  await click(buttonIn(section("Model providers"), "Add provider"));
  await click([...dialog().querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.includes("OpenAI-compatible provider")));
  await submit();
  expect(writes()[0]).toEqual(["PUT", `${BASE}/providers/deepseek`, expect.objectContaining({
    endpoint: { baseUrl: "https://api.deepseek.com", headers: {}, apiKinds: ["openai:completions"] }, replace: false, bindable: false,
  })]);
  await click(button("Done"));

  mocks.api.mockClear();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for Team OpenAI"]'));
  await click(button("Remove key"));
  expect(document.body.querySelector('[role="alertdialog"]')!.textContent).toContain("Universes that use this vault lose this provider.");
  await confirm("Remove key");
  expect(writes()).toEqual([["DELETE", `${BASE}/providers/model%3Aopenai`, undefined]]);
});

it("requires the allowed URL of a token that stays inside Lightspeed and says why", async () => {
  await show();
  await click(buttonIn(section("Credentials"), "Add credential"));
  expect(dialog().textContent).toContain("Add a token");
  // A shared vault takes tokens only.
  expect(dialog().textContent).not.toContain("Secret type");
  expect(dialog().textContent).toContain("so a universe that uses the vault cannot have it sent to a server of its own");
  await type("#secret-name", "Tracker");
  await type("#secret-value", "token-value");
  await submit();
  expect(dialog().textContent).toContain("enter the URL this token may be sent to");
  expect(writes()).toEqual([]);
  await type("#secret-audience", "https://tracker.example.com");
  await submit();
  expect(writes()).toEqual([["POST", `${BASE}/credentials`, { secret: "token-value", exposure: "brokered", audience: "https://tracker.example.com", displayName: "Tracker" }]]);
});

it("asks for no URL when the token is retrievable", async () => {
  await show();
  await click(buttonIn(section("Credentials"), "Add credential"));
  await click(dialog().querySelector<HTMLElement>('[aria-label="Allow environments to retrieve this credential"]'));
  expect(dialog().querySelector("#secret-audience")).toBeNull();
  await type("#secret-value", "token-value");
  await submit();
  expect(writes()).toEqual([["POST", `${BASE}/credentials`, { secret: "token-value", exposure: "retrievable" }]]);
});

it("replaces a credential's value and revokes it from its details", async () => {
  await show();
  await click(container.querySelector<HTMLButtonElement>('[aria-label="Details for tracker token"]'));
  expect(dialog().textContent).toContain("Allowed URL");
  await click(button("Replace value"));
  await type("#replace-value", "next-value");
  await submit();
  expect(writes()).toEqual([["POST", `${BASE}/credentials/tracker/replace`, { secret: "next-value" }]]);

  mocks.api.mockClear();
  await click(button("Revoke credential"));
  expect(document.body.querySelector('[role="alertdialog"]')!.textContent).toContain("stops receiving its token");
  await confirm("Revoke credential");
  expect(writes()).toEqual([["DELETE", `${BASE}/credentials/tracker`, undefined]]);
  expect(container.textContent).toContain("Every credential here is revoked.");
});

it("renames the vault and follows its new handle", async () => {
  await show();
  expect(buttonIn(section("Settings"), "Save")!.disabled).toBe(true);
  await type("#vault-name", "Team credentials");
  await type("#vault-handle", "team-keys");
  await click(buttonIn(section("Settings"), "Save"));
  expect(writes()).toEqual([["PUT", BASE, { displayName: "Team credentials", handle: "team-keys" }]]);
  await waitForUi(() => expect(location()).toBe("/admin/platform/vaults/team-keys"));
  expect(container.querySelector("h1")?.textContent).toBe("Team credentials");
});

it("shows the runtime's reason when a vault that universes still use is deleted", async () => {
  deletionRefusal = "would take away vaults that are still used: team in factory (MCP server tracker); change those first";
  await show();
  await click(buttonIn(section("Settings"), "Delete vault"));
  await confirm("Delete vault");
  expect(document.querySelector('[role="alertdialog"] [role="alert"]')?.textContent).toBe(deletionRefusal);
  expect(location()).toBe("/admin/platform/vaults/team");
});

it("deletes a vault after confirming and returns to the list", async () => {
  await show();
  await click(buttonIn(section("Settings"), "Delete vault"));
  expect(writes()).toEqual([]);
  await confirm("Delete vault");
  expect(writes()).toEqual([["DELETE", BASE, undefined]]);
  await waitForUi(() => expect(location()).toBe("/admin/platform/vaults"));
});

const rulesSection = () => section("Where it applies");
const ruleRows = () => [...rulesSection().querySelectorAll('ul[aria-label="Rules"] li')].map((row) => row.textContent);

it("shows where the vault applies, broadest first", async () => {
  await show();
  // An organization is named once the organizations are read, by its handle until then.
  await waitForUi(() => expect(ruleRows()).toEqual(["All universesRequired · position 2", "ResearchOffered"]));
  // The section sits between the vault's credentials and its settings.
  expect([...container.querySelectorAll("section h2")].map((heading) => heading.textContent))
    .toEqual(["Model providers", "Credentials", "Where it applies", "Settings"]);
});

it("adds a rule for a personal organization and says what changed", async () => {
  await show();
  await settle();
  await selectOption(rulesSection().querySelector<HTMLElement>('[aria-label="Applies to"]')!, "One organization");
  expect(buttonIn(rulesSection(), "Add rule")!.disabled).toBe(true);
  await selectOption(rulesSection().querySelector<HTMLElement>('[aria-label="Organization"]')!, "Ada (personal)");
  await selectOption(rulesSection().querySelector<HTMLElement>('[aria-label="Mode"]')!, "Offered");
  // An offered vault has no place among required ones.
  expect(rulesSection().querySelector("#vault-rule-position")).toBeNull();
  await click(buttonIn(rulesSection(), "Add rule"));
  expect(writes()).toEqual([["PUT", RULES, { rules: [
    { scope: "deployment", mode: "required", position: 2 },
    { scope: "organization", organization: "org-research", mode: "offered", position: 0 },
    { scope: "organization", organization: "org-ada", mode: "offered" },
  ] }]]);
  expect(ruleRows()).toEqual(["All universesRequired · position 2", "Ada (personal)Offered", "ResearchOffered"]);
  expect(rulesSection().querySelector('[role="status"]')?.textContent).toBe("Attached to 2 universes, detached from 0 universes.");
});

it("updates the rule of a scope that already has one", async () => {
  await show();
  expect(buttonIn(rulesSection(), "Update rule")).toBeTruthy();
  await type("#vault-rule-position", "5");
  await click(buttonIn(rulesSection(), "Update rule"));
  expect(writes()).toEqual([["PUT", RULES, { rules: [
    { scope: "organization", organization: "org-research", mode: "offered", position: 0 },
    { scope: "deployment", mode: "required", position: 5 },
  ] }]]);
});

it("keeps a required rule's position when it is updated without a new one", async () => {
  await show();
  expect(container.querySelector<HTMLInputElement>("#vault-rule-position")!.placeholder).toBe("2");
  await click(buttonIn(rulesSection(), "Update rule"));
  expect(writes()).toEqual([["PUT", RULES, { rules: [
    { scope: "organization", organization: "org-research", mode: "offered", position: 0 },
    { scope: "deployment", mode: "required", position: 2 },
  ] }]]);
});

it("ignores a position it does not use", async () => {
  await show();
  await type("#vault-rule-position", "-1");
  expect(buttonIn(rulesSection(), "Update rule")!.disabled).toBe(true);
  await selectOption(rulesSection().querySelector<HTMLElement>('[aria-label="Mode"]')!, "Offered");
  expect(buttonIn(rulesSection(), "Update rule")!.disabled).toBe(false);
  await click(buttonIn(rulesSection(), "Update rule"));
  expect(writes()).toEqual([["PUT", RULES, { rules: [
    { scope: "organization", organization: "org-research", mode: "offered", position: 0 },
    { scope: "deployment", mode: "offered" },
  ] }]]);
});

it("removes a rule, and shows the universes named when that is refused", async () => {
  rulesRefusal = "would take away vaults that are still used: team in factory (MCP server tracker); change those first";
  await show();
  await click(rulesSection().querySelector<HTMLElement>('[aria-label="Remove the rule for Research"]'));
  expect(writes()).toEqual([["PUT", RULES, { rules: [{ scope: "deployment", mode: "required", position: 2 }] }]]);
  expect(rulesSection().querySelector('[role="alert"]')?.textContent).toBe(rulesRefusal);
  expect(ruleRows()).toHaveLength(2);

  rulesRefusal = null;
  await click(rulesSection().querySelector<HTMLElement>('[aria-label="Remove the rule for Research"]'));
  expect(ruleRows()).toEqual(["All universesRequired · position 2"]);
});
