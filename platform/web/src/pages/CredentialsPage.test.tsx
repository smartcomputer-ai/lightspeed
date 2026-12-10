// @vitest-environment jsdom
import { act } from "react";
import { organizationActions, universeActions } from "@lightspeed-ai/platform-shared";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SecretCredential } from "@/api";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { CredentialsPage, isReplaceable } from "./CredentialsPage";
import { settleQueries } from "@/test/settle-queries";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({ useActiveUniverse: () => ({ universe: { id: "universe", role: "operator", actions: [...universeActions(["operator"])], handle: "test", name: "Test" }, handle: "test", isLoading: false }) }));

function credential(credentialId: string, providerKind: string, extra: Partial<SecretCredential> = {}): SecretCredential {
  return {
    credentialId, providerId: credentialId, providerKind, displayName: `${credentialId} credential`, status: "active", exposure: "brokered",
    createdBy: { kind: "local" }, hasSecret: true, hasRefreshToken: false, leaseCount: 0, createdAtMs: 1, updatedAtMs: 1, ...extra,
  };
}
const reusable = [
  credential("bearer", "staticToken"),
  credential("environment", "staticToken", { providerId: "environment-secret" }),
  credential("installation", "gitHubApp", { providerId: "github-app:1" }),
  credential("oauth", "customOAuth", { hasRefreshToken: true }),
];
const hidden = [
  credential("mcp-login", "mcpOAuth"),
  credential("model-login", "modelOAuth"),
  credential("model-key", "modelApiKey"),
  credential("model-endpoint", "modelEndpoint"),
];
const app = {
  providerId: "github-app:1", providerKind: "gitHubApp", displayName: "Acme App", hasSecret: true, status: "active",
  config: { type: "githubApp", appId: "1", apiBaseUrl: "https://api.github.com" }, createdAtMs: 1, updatedAtMs: 1,
};
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  mocks.api.mockReset().mockImplementation(async (_method: string, path: string) => {
    if (path.endsWith("/access")) return { actions: ["read", "configureResource"], resources: [] };
    if (path.endsWith("/secrets")) return { providers: [], credentials: [...hidden, ...reusable] };
    if (path.endsWith("/integrations/github")) return { apps: [app], credentials: [reusable[2]] };
    throw new Error(`Unexpected request: ${path}`);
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
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

/// The topmost open dialog.
const topDialog = () => [...document.body.querySelectorAll<HTMLElement>('[role="dialog"]')].at(-1)!;
const buttonIn = (scope: ParentNode, label: string) => [...scope.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.trim() === label);
/// Opens a credential's details from its row.
async function openDetails(name: string) {
  const trigger = container.querySelector<HTMLButtonElement>(`[aria-label="Details for ${name}"]`);
  expect(trigger, `Missing details for ${name}`).not.toBeNull();
  await act(async () => trigger!.click());
  await settleQueries(client);
  return topDialog();
}

it("lists reusable credentials only and points model and MCP logins at their pages", async () => {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter>
      <CredentialsPage />
    </MemoryRouter></PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settleQueries(client);

  const table = container.querySelector("table")!;
  expect(table.querySelectorAll("tbody tr")).toHaveLength(reusable.length);
  for (const credential of reusable) expect(table.textContent).toContain(`${credential.credentialId} credential`);
  for (const credential of hidden) expect(container.textContent).not.toContain(`${credential.credentialId} credential`);
  expect(table.textContent).toContain("Environment secret");
  expect(table.textContent).toContain("GitHub App");

  const links = Object.fromEntries([...container.querySelectorAll("a")].map((link) => [link.textContent, link.getAttribute("href")]));
  expect(links).toMatchObject({ Models: "/u/test/models", "MCP servers": "/u/test/mcp-servers" });
  expect(container.textContent).toContain("GitHub Apps");
  expect(container.textContent).toContain("Acme App");
  expect(container.textContent).toContain("1 installation connected");
  // Registered and connected with the CLI: nothing here configures an App.
  expect(container.querySelector('table[aria-label="GitHub Apps"] button')).toBeNull();
  expect(container.textContent).not.toContain("Connect a GitHub App");
  // A row opens its details, whose footer holds the credential's actions.
  const details = await openDetails("bearer credential");
  expect(details.textContent).toContain("bearer");
  expect(buttonIn(details, "Revoke credential")).toBeTruthy();
  expect(buttonIn(details, "Replace value")).toBeTruthy();
});

it("offers a new value only for active tokens and environment secrets", () => {
  expect(isReplaceable(credential("bearer", "staticToken"))).toBe(true);
  expect(isReplaceable(credential("environment", "staticToken", { providerId: "environment-secret" }))).toBe(true);
  expect(isReplaceable(credential("revoked", "staticToken", { status: "revoked" }))).toBe(false);
  expect(isReplaceable(credential("installation", "gitHubApp"))).toBe(false);
  expect(isReplaceable(credential("oauth", "customOAuth"))).toBe(false);
});

it("replaces an environment secret's value exactly, under the same credential", async () => {
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method: string, path: string, body?: unknown) => {
    if (method === "POST" && path.endsWith("/replace")) return reusable[1];
    return implementation(method, path, body);
  });
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter>
      <CredentialsPage />
    </MemoryRouter></PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settleQueries(client);

  // GitHub App installations and OAuth have no such action, in their row or details.
  expect(container.querySelector('[aria-label="Replace value of installation credential"]')).toBeNull();
  expect(container.querySelector('[aria-label="Replace value of oauth credential"]')).toBeNull();
  expect(buttonIn(await openDetails("installation credential"), "Replace value")).toBeUndefined();
  await act(async () => { await client.invalidateQueries(); });
  root.render(<></>);
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter>
      <CredentialsPage />
    </MemoryRouter></PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settleQueries(client);
  // The value dialog opens over the details.
  await act(async () => buttonIn(await openDetails("environment credential"), "Replace value")!.click());
  await settleQueries(client);

  const dialog = topDialog();
  expect(dialog.textContent).toContain("keeps its ID");
  const field = dialog.querySelector<HTMLTextAreaElement>("textarea#replace-value")!;
  expect(field).not.toBeNull();
  const value = "-----BEGIN KEY-----\nline\n-----END KEY-----\n";
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(field, value);
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });
  const submit = [...dialog.querySelectorAll<HTMLButtonElement>('button[type="submit"]')].at(-1)!;
  await act(async () => submit.click());
  await settleQueries(client);

  const call = mocks.api.mock.calls.find(([method, path]) => method === "POST" && (path as string).endsWith("/replace"));
  expect(call?.[1]).toBe("/api/ui/universes/universe/secrets/credentials/environment/replace");
  expect(call?.[2]).toEqual({ secret: value });
});


const tracker = credential("tracker", "staticToken", { providerId: "static", displayName: "Issue tracker token", hasSecret: false });
const crm = credential("crm-token", "staticToken", { providerId: "static", displayName: null, hasSecret: false });
const trackerServer = {
  serverId: "tracker", displayName: "Tracker", serverUrl: "https://tracker.example/mcp", defaultServerLabel: "tracker",
  execution: "runtime", exposure: "inject", approval: "never", allowPrivateNetwork: false, authPolicy: { type: "none" },
  headers: { "x-api-key": { type: "credential", credentialId: "tracker" } }, status: "active", revision: 1, createdAtMs: 1, updatedAtMs: 1,
};
const bearerServer = { ...trackerServer, serverId: "crm", displayName: null, headers: null, authPolicy: { type: "requiredBearer" }, credential: { type: "credential", credentialId: "crm-token" } };
const gateway = {
  providerId: "gateway", providerRowId: "model:gateway", usableForModels: true, providerKind: "modelEndpoint", displayName: "Gateway",
  config: { type: "modelEndpoint", endpoint: { baseUrl: "https://gateway.example/v1", apiKinds: ["openai:completions"], headers: { "x-tenant-key": { type: "credential", credentialId: "tracker" } } } },
  hasSecret: true, status: "active", createdAtMs: 1, updatedAtMs: 1,
};

async function renderWithMissingValues(credentials: SecretCredential[]) {
  mocks.api.mockImplementation(async (method: string, path: string) => {
    if (path.endsWith("/secrets")) return { providers: [gateway], credentials: [...reusable, ...credentials] };
    if (path.endsWith("/mcp-servers")) return [trackerServer, bearerServer];
    if (path.endsWith("/integrations/github")) return { apps: [], credentials: [] };
    if (method === "POST" && path.endsWith("/replace")) return { ...tracker, hasSecret: true };
    throw new Error(`Unexpected request: ${path}`);
  });
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter>
      <CredentialsPage />
    </MemoryRouter></PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settleQueries(client);
}

const callout = () => container.querySelector<HTMLElement>('[data-slot="info-box"][data-tone="warning"]');

it("marks each credential without a value and lists them at the top with where they are used", async () => {
  await renderWithMissingValues([tracker]);

  const rows = [...container.querySelectorAll("tbody tr")];
  const row = (name: string) => rows.find((candidate) => candidate.textContent?.includes(name))!;
  expect(row("Issue tracker token").textContent).toContain("No value yet");
  expect(row("bearer credential").textContent).not.toContain("No value yet");
  // Its row offers to set it; a token with a value, to replace it.
  expect(row("Issue tracker token").querySelector('[aria-label="Set value of Issue tracker token"]')?.textContent).toBe("Set value");
  expect(row("bearer credential").querySelector('[aria-label="Replace value of bearer credential"]')).not.toBeNull();
  // Its details say so and offer to set it, not to replace it.
  const details = await openDetails("Issue tracker token");
  expect(details.textContent).toContain("Anything that uses it fails until its value is set.");
  expect(details.textContent).toContain("Used by");
  expect(buttonIn(details, "Set value")).toBeTruthy();
  expect(buttonIn(details, "Replace value")).toBeUndefined();

  expect(callout()!.textContent).toContain("1 credential needs a value");
  const entries = [...callout()!.querySelectorAll("li")];
  expect(entries).toHaveLength(1);
  expect(entries[0]!.textContent).toContain("Issue tracker token");
  expect(entries[0]!.textContent).toContain("Used by: MCP server Tracker, model provider Gateway");
  expect(entries[0]!.querySelector("button")!.textContent).toBe("Set value");
});

it("counts several credentials without a value and names one without a display name by its ID", async () => {
  await renderWithMissingValues([tracker, crm]);
  expect(callout()!.textContent).toContain("2 credentials need a value");
  const entries = [...callout()!.querySelectorAll("li")].map((entry) => entry.textContent);
  expect(entries.find((text) => text?.includes("crm-token"))).toContain("Used by: MCP server crm");
});

it("shows no callout when every credential has a value", async () => {
  await renderWithMissingValues([]);
  expect(callout()).toBeNull();
  expect(container.textContent).not.toContain("No value yet");
  expect(mocks.api.mock.calls.some(([, path]) => String(path).endsWith("/mcp-servers"))).toBe(false);
});

it("sets the first value of a credential from the callout, without talk of replacing", async () => {
  await renderWithMissingValues([tracker]);
  await act(async () => callout()!.querySelector<HTMLButtonElement>('[aria-label="Set value of Issue tracker token"]')!.click());

  const dialog = [...document.body.querySelectorAll<HTMLElement>('[role="dialog"]')].at(-1)!;
  expect(dialog.querySelector("h2")?.textContent).toBe("Set value");
  expect(dialog.textContent).toContain("has no value yet");
  expect(dialog.textContent).not.toMatch(/replace|old value|new value/i);
  const field = dialog.querySelector<HTMLInputElement>("input#replace-value")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(field, "tracker-secret");
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });
  const submit = [...dialog.querySelectorAll<HTMLButtonElement>('button[type="submit"]')].at(-1)!;
  expect(submit.textContent).toBe("Set value");
  await act(async () => submit.click());
  await settleQueries(client);

  const call = mocks.api.mock.calls.find(([method, path]) => method === "POST" && (path as string).endsWith("/replace"));
  expect(call?.[1]).toBe("/api/ui/universes/universe/secrets/credentials/tracker/replace");
  expect(call?.[2]).toEqual({ secret: "tracker-secret" });
});

it("lists what shared vaults hold in the same table, marked with their vault and with no way to change them", async () => {
  const TEAM = "6c696768-7473-4065-8064-0000000000a1";
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method: string, path: string) => {
    if (path.endsWith("/secrets")) return {
      providers: [], credentials: [reusable[0]],
      shared: { providers: [], credentials: [
        credential("tracker", "staticToken", { displayName: "Tracker token", vault: TEAM, audience: "https://tracker.example.com" }),
        credential("deploy", "staticToken", { displayName: "Deploy key", vault: TEAM, exposure: "retrievable", hasSecret: false }),
        credential("gone", "staticToken", { displayName: "Gone token", vault: TEAM, status: "revoked" }),
      ] },
    };
    if (path.endsWith("/vaults")) return { vaults: [{ vaultId: "universe", own: true, position: 0, handle: null, displayName: null }, { vaultId: TEAM, own: false, position: 1, handle: "team", displayName: null }] };
    return implementation(method, path);
  });
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter>
      <CredentialsPage />
    </MemoryRouter></PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settleQueries(client);
  expect(container.textContent).not.toContain("Shared with this universe");
  expect(container.querySelector('table[aria-label="Shared credentials"]')).toBeNull();
  const rows = [...container.querySelector("table")!.querySelectorAll("tbody tr")];
  const shared = rows.filter((row) => row.textContent!.includes("Shared from"));
  // A vault without a display name is named by its handle; a revoked one is left out.
  expect(shared.map((row) => row.querySelector("td .font-medium")!.textContent)).toEqual(["Tracker token", "Deploy key"]);
  expect(shared.map((row) => row.textContent!.includes("Shared from vault team"))).toEqual([true, true]);
  expect(shared[1]!.textContent).toContain("No value yet");
  // Neither their rows nor their details offer anything to change.
  expect(shared.some((row) => row.querySelector('[aria-label^="Replace value"], [aria-label^="Set value"]'))).toBe(false);
  const details = await openDetails("Tracker token");
  expect(details.textContent).toContain("From the shared vault team");
  expect(details.textContent).toContain("https://tracker.example.com");
  expect(buttonIn(details, "Revoke credential")).toBeUndefined();
  expect(buttonIn(details, "Replace value")).toBeUndefined();
  expect(buttonIn(details, "Set value")).toBeUndefined();
  // The universe's own credential comes first.
  expect(rows[0]!.textContent).not.toContain("Shared from");
  expect(container.textContent).not.toContain("Gone token");
});
