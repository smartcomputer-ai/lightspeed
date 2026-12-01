// @vitest-environment jsdom
import { act } from "react";
import { organizationActions, universeActions } from "@lightspeed-ai/platform-shared";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SecretGrant } from "@/api";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { CredentialsPage, isReplaceable } from "./CredentialsPage";
import { settleQueries } from "@/test/settle-queries";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({ useActiveUniverse: () => ({ universe: { id: "universe", role: "operator", actions: [...universeActions(["operator"])], handle: "test", name: "Test" }, handle: "test", isLoading: false }) }));

function grant(grantId: string, providerKind: string, extra: Partial<SecretGrant> = {}): SecretGrant {
  return {
    grantId, providerId: grantId, providerKind, displayName: `${grantId} credential`, status: "active", exposure: "brokered",
    createdBy: { kind: "local" }, hasAccessToken: true, hasRefreshToken: false, leaseCount: 0, createdAtMs: 1, updatedAtMs: 1, ...extra,
  };
}
const reusable = [
  grant("bearer", "staticToken"),
  grant("environment", "staticToken", { providerId: "environment-secret" }),
  grant("installation", "gitHubApp", { providerId: "github-app:1" }),
  grant("oauth", "customOAuth", { hasRefreshToken: true }),
];
const hidden = [
  grant("mcp-login", "mcpOAuth"),
  grant("model-login", "modelOAuth"),
  grant("model-key", "modelApiKey"),
  grant("model-endpoint", "modelEndpoint"),
];
const app = {
  providerId: "github-app:1", providerKind: "gitHubApp", displayName: "Acme App", hasCredential: true, status: "active",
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
    if (path.endsWith("/secrets")) return { providers: [], grants: [...hidden, ...reusable] };
    if (path.endsWith("/integrations/github")) return { apps: [app], grants: [reusable[2]] };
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

it("lists reusable credentials only and points model and MCP logins at their pages", async () => {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter>
      <CredentialsPage />
    </MemoryRouter></PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settleQueries(client);

  const table = container.querySelector("table")!;
  expect(table.querySelectorAll("tbody tr")).toHaveLength(reusable.length);
  for (const credential of reusable) expect(table.textContent).toContain(`${credential.grantId} credential`);
  for (const credential of hidden) expect(container.textContent).not.toContain(`${credential.grantId} credential`);
  expect(table.textContent).toContain("Environment secret");
  expect(table.textContent).toContain("GitHub App");

  const links = Object.fromEntries([...container.querySelectorAll("a")].map((link) => [link.textContent, link.getAttribute("href")]));
  expect(links).toMatchObject({ Models: "/u/test/models", "MCP servers": "/u/test/mcp-servers" });
  expect(container.textContent).toContain("GitHub Apps");
  expect(container.textContent).toContain("Acme App");
  expect(container.textContent).toContain("1 installation granted");
  expect(container.querySelector('[aria-label="Revoke bearer credential"]')).not.toBeNull();
});

it("offers a new value only for active tokens and environment secrets", () => {
  expect(isReplaceable(grant("bearer", "staticToken"))).toBe(true);
  expect(isReplaceable(grant("environment", "staticToken", { providerId: "environment-secret" }))).toBe(true);
  expect(isReplaceable(grant("revoked", "staticToken", { status: "revoked" }))).toBe(false);
  expect(isReplaceable(grant("installation", "gitHubApp"))).toBe(false);
  expect(isReplaceable(grant("oauth", "customOAuth"))).toBe(false);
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

  // GitHub App installations and OAuth have no such action.
  expect(container.querySelector('[aria-label="Replace value of installation credential"]')).toBeNull();
  expect(container.querySelector('[aria-label="Replace value of oauth credential"]')).toBeNull();
  const trigger = container.querySelector<HTMLButtonElement>('[aria-label="Replace value of environment credential"]')!;
  expect(trigger).not.toBeNull();
  await act(async () => trigger.click());

  const dialog = [...document.body.querySelectorAll<HTMLElement>('[role="dialog"]')].at(-1)!;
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
  expect(call?.[1]).toBe("/api/ui/universes/universe/secrets/grants/environment/replace");
  expect(call?.[2]).toEqual({ value });
});


const tracker = grant("tracker", "staticToken", { providerId: "static", displayName: "Issue tracker token", hasAccessToken: false });
const crm = grant("crm-token", "staticToken", { providerId: "static", displayName: null, hasAccessToken: false });
const trackerServer = {
  serverId: "tracker", displayName: "Tracker", serverUrl: "https://tracker.example/mcp", defaultServerLabel: "tracker",
  execution: "runtime", exposure: "inject", approval: "never", allowPrivateNetwork: false, authPolicy: { type: "none" },
  headers: { "x-api-key": { type: "credential", grantId: "tracker" } }, status: "active", revision: 1, createdAtMs: 1, updatedAtMs: 1,
};
const bearerServer = { ...trackerServer, serverId: "crm", displayName: null, headers: null, authPolicy: { type: "requiredBearer" }, credential: { type: "authGrant", grantId: "crm-token" } };
const gateway = {
  providerId: "gateway", credentialId: "model:gateway", usableForModels: true, providerKind: "modelEndpoint", displayName: "Gateway",
  config: { type: "modelEndpoint", endpoint: { baseUrl: "https://gateway.example/v1", apiKinds: ["openai:completions"], headers: { "x-tenant-key": { type: "credential", grantId: "tracker" } } } },
  hasCredential: true, status: "active", createdAtMs: 1, updatedAtMs: 1,
};

async function renderWithMissingValues(grants: SecretGrant[]) {
  mocks.api.mockImplementation(async (method: string, path: string) => {
    if (path.endsWith("/secrets")) return { providers: [gateway], grants: [...reusable, ...grants] };
    if (path.endsWith("/mcp-servers")) return [trackerServer, bearerServer];
    if (path.endsWith("/integrations/github")) return { apps: [], grants: [] };
    if (method === "POST" && path.endsWith("/replace")) return { ...tracker, hasAccessToken: true };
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
  const rowAction = row("Issue tracker token").querySelector<HTMLButtonElement>('[aria-label="Set value of Issue tracker token"]')!;
  expect(rowAction.title).toBe("Set value");
  expect(row("bearer credential").querySelector('[aria-label="Replace value of bearer credential"]')).not.toBeNull();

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
  expect(call?.[1]).toBe("/api/ui/universes/universe/secrets/grants/tracker/replace");
  expect(call?.[2]).toEqual({ value: "tracker-secret" });
});
