// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { organizationActions, universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { PermissionIdentityProvider } from "@/lib/permissions";
import { ModelsPage } from "./ModelsPage";
import { ApiError, type ModelDefaults } from "@/api";
import { settleQueries } from "@/test/settle-queries";

const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "operator" }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({ useActiveUniverse: () => ({ universe: { id: "universe", role: mocks.role, actions: [...universeActions([mocks.role as never])], handle: "test", name: "Test" }, handle: "test", isLoading: false }) }));

const legacy = {
  providerId: "anthropic", providerRowId: "anthropic", usableForModels: false, providerKind: "modelApiKey",
  config: { type: "modelApiKey" }, hasSecret: true, status: "active", createdAtMs: 1, updatedAtMs: 1,
};
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
let defaults: ModelDefaults;
let actions: string[];
let discoveryFails: boolean;
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  defaults = { revision: 7, agentRun: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6-sol" }, speechToText: null };
  actions = ["read", "configureResource"];
  discoveryFails = false;
  mocks.role = "operator";
  mocks.api.mockReset().mockImplementation(async (method: string, path: string, body?: { slot: "agentRun" | "speechToText"; expectedRevision: number; model: ModelDefaults["agentRun"] }) => {
    if (path.endsWith("/access")) return { actions, resources: [] };
    if (path.endsWith("/models/defaults")) {
      if (method === "PUT") {
        if (body!.expectedRevision !== defaults.revision) throw new ApiError(409, { error: "defaults changed" });
        defaults = { ...defaults, revision: defaults.revision + 1, [body!.slot]: body!.model };
      }
      return defaults;
    }
    if (path.endsWith("/secrets")) return { providers: [legacy], credentials: [] };
    // The endpoint header editor offers the universe's token credentials.
    if (path.endsWith("/credentials?scope=own")) return [];
    if (path.endsWith("/integrations/model-keys")) return { ...legacy, providerId: "openai", providerRowId: "model:openai", usableForModels: true };
    if (path.endsWith("/models")) {
      if (discoveryFails) throw new Error("discovery unavailable");
      return { models: [{ providerId: "openai", apiKind: "openai:audio-transcriptions", model: "speech-model", capabilities: {} }, { providerId: "openai", apiKind: "openai:responses", model: "agent-model", capabilities: {} }], providers: [{ providerId: "openai", apiKinds: ["openai:responses", "openai:audio-transcriptions"], credential: "configured", credentialSource: "vault", vault: "6c696768-7473-4065-8064-0000000000a1" }] };
    }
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
async function show(path = "/") {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter initialEntries={[path]}>
      <ModelsPage />
    </MemoryRouter></PermissionIdentityProvider></QueryClientProvider>,
  ));
  await settleQueries(client);
}
function button(label: string) {
  return [...document.body.querySelectorAll<HTMLButtonElement>("button")].find((node) => node.textContent?.trim() === label);
}

it("lists model providers with the legacy-credential warning", async () => {
  await show();
  expect(container.querySelector("h1")?.textContent).toBe("Models");
  expect(container.textContent).toContain("Provider connections and default models for agents in this universe.");
  expect(container.textContent).toContain("A legacy credential below has an incorrect internal ID");
  const rows = [...container.querySelectorAll("table:has(thead) tbody tr")].map((row) => row.textContent);
  expect(rows).toHaveLength(1);
  expect(rows[0]).toContain("Anthropic");
  expect(rows[0]).toContain("Needs attention");
  expect([...container.querySelectorAll("table thead th")].map((cell) => cell.textContent)).toEqual(["Provider", "Connection", "Status", "Details"]);
});

it("reports failed inventory reads without claiming there are no providers", async () => {
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path, body) => {
    if (path.endsWith("/secrets")) throw new Error("Inventory unavailable");
    return implementation(method, path, body);
  });
  await show();
  expect(container.textContent).toContain("Model providers unavailable");
  expect(container.textContent).not.toContain("No model providers yet");
});

it("lets readers inspect model connection details and restores focus on dismissal", async () => {
  mocks.role = "viewer";
  await show();
  const trigger = container.querySelector<HTMLButtonElement>('[aria-label="Details for Anthropic"]')!;
  expect(trigger.getAttribute("aria-haspopup")).toBe("dialog");
  await act(async () => trigger.click());
  await settleQueries(client);
  const dialog = document.body.querySelector('[role="dialog"]')!;
  expect(dialog.textContent).toContain("Provider ID");
  expect(dialog.textContent).not.toContain("Credential ID");
  expect(dialog.textContent).toContain("Updated");
  expect(dialog.textContent).toContain("Needs attention");
  expect(button("Replace key")).toBeUndefined();
  expect(button("Remove key")).toBeUndefined();
  await act(async () => dialog.querySelector<HTMLButtonElement>('[data-slot="dialog-close"]')!.click());
  await settleQueries(client);
  expect(document.activeElement).toBe(trigger);
});

async function click(label: string) {
  await act(async () => button(label)!.click());
  await settleQueries(client, { minSteps: 4 });
}
async function enterModel(value: string) {
  const input = document.body.querySelector<HTMLInputElement>('input[placeholder="Model name"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

it("saves an unlisted model while discovery is unavailable, then explicitly clears it", async () => {
  discoveryFails = true;
  await show();
  expect(container.textContent).toContain("OpenAI · gpt-6-sol");
  expect(container.textContent).toContain("Provider status could not be checked");
  await click("Change");
  await enterModel("private-model");
  await click("Save default");
  expect(defaults).toMatchObject({ revision: 8, agentRun: { model: "private-model" } });
  expect(container.textContent).toContain("OpenAI · private-model");
  await click("Clear");
  expect(defaults).toMatchObject({ revision: 9, agentRun: null });
  expect(container.textContent).toContain("No default selected");
  const writes = mocks.api.mock.calls.filter(([method]) => method === "PUT");
  expect(writes.map(([, , body]) => body.expectedRevision)).toEqual([7, 8]);
  expect(writes[1]?.[2]).toEqual({ slot: "agentRun", model: null, expectedRevision: 8 });
});

it("keeps a stale draft on conflict until the user reloads the saved choice", async () => {
  await show();
  await click("Change");
  await enterModel("my-edit");
  defaults = { ...defaults, revision: 8, agentRun: { ...defaults.agentRun!, model: "concurrent-edit" } };
  await click("Save default");
  expect(document.body.textContent).toContain("Defaults changed elsewhere");
  expect(document.body.querySelector<HTMLInputElement>('input[placeholder="Model name"]')!.value).toBe("my-edit");
  expect(mocks.api.mock.calls.filter(([method]) => method === "PUT")).toHaveLength(1);
  await click("Reload saved default");
  expect(document.body.querySelector<HTMLInputElement>('input[placeholder="Model name"]')!.value).toBe("concurrent-edit");
  await enterModel("reviewed-edit");
  await click("Save default");
  expect(defaults).toMatchObject({ revision: 9, agentRun: { model: "reviewed-edit" } });
});

it("shows defaults without edit controls to a read-only member", async () => {
  actions = ["read"];
  mocks.role = "viewer";
  await show();
  expect(container.textContent).toContain("OpenAI · gpt-6-sol");
  expect(button("Change")).toBeUndefined();
  expect(button("Clear")).toBeUndefined();
  expect(button("Add provider")).toBeUndefined();
});

it("offers model providers only when adding", async () => {
  await show();
  await act(async () => button("Add provider")!.click());
  await act(async () => { await vi.advanceTimersByTimeAsync(5); });
  const dialog = document.body.querySelector('[role="dialog"]')!;
  expect(dialog.textContent).toContain("Add model provider");
  for (const name of ["OpenAI (API key)", "Anthropic (API key)", "OpenAI-compatible provider"]) {
    expect(dialog.textContent).toContain(name);
  }
  expect(dialog.textContent).not.toContain("GitHub");
});

it("opens the requested provider form from a readiness deep link", async () => {
  await show("/?add=openAiApiKey");
  const dialog = document.body.querySelector('[role="dialog"]')!;
  expect(dialog.textContent).toContain("OpenAI (API key)");
  expect(dialog.querySelector("input[type=password]")).not.toBeNull();
});

it("offers default selection after adding a provider without changing it automatically", async () => {
  await show("/?add=openAiApiKey");
  const input = document.body.querySelector<HTMLInputElement>('input[type="password"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, "test-key");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  const form = input.closest("form")!;
  await act(async () => form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })));
  await settleQueries(client, { minSteps: 4 });
  expect(button("Choose default model")).toBeDefined();
  expect(mocks.api.mock.calls.filter(([method]) => method === "PUT")).toHaveLength(0);
  await click("Choose default model");
  expect(document.body.textContent).toContain("Default model for agent runs");
  expect(document.body.querySelector<HTMLInputElement>('input[placeholder="Model name"]')!.value).toBe("gpt-6-sol");
});

it("configures speech separately from the agent default and clears only speech", async () => {
  await show();
  const row = () => container.querySelector('tr[aria-label="Speech-to-text"]')!;
  expect(row().textContent).toContain("No default selected");
  await act(async () => row().querySelector<HTMLButtonElement>("button")!.click());
  const provider = document.body.querySelector<HTMLInputElement>('input[placeholder="Provider ID"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(provider, "openai");
    provider.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await enterModel("speech-model");
  await click("Save default");
  expect(defaults).toMatchObject({ revision: 8, agentRun: { model: "gpt-6-sol" }, speechToText: { providerId: "openai", apiKind: "openai:audio-transcriptions", model: "speech-model" } });
  expect(row().textContent).toContain("Provider configured");
  await act(async () => [...row().querySelectorAll("button")].find((button) => button.textContent === "Clear")!.click());
  expect(defaults).toMatchObject({ revision: 9, agentRun: { model: "gpt-6-sol" }, speechToText: null });
  expect(mocks.api.mock.calls.filter(([method]) => method === "PUT").map(([, , body]) => body.slot)).toEqual(["speechToText", "speechToText"]);
});

it("shows a slot the universe leaves unset, and one it clears, as unset", async () => {
  await show();
  const speech = container.querySelector('tr[aria-label="Speech-to-text"]')!;
  expect(speech.textContent).toContain("No default selected");
  expect([...speech.querySelectorAll("button")].map((node) => node.textContent)).toEqual(["Choose model"]);
  const row = () => container.querySelector('tr[aria-label="Agent runs"]')!;
  expect(row().textContent).toContain("OpenAI · gpt-6-sol");
  await act(async () => [...row().querySelectorAll("button")].find((button) => button.textContent === "Clear")!.click());
  await settleQueries(client);
  expect(row().textContent).toContain("No default selected");
  expect(row().textContent).not.toContain("gpt-6-sol");
});

it("warns on a provider's details that a header credential has no value", async () => {
  const gateway = {
    providerId: "gateway", providerRowId: "model:gateway", usableForModels: true, providerKind: "modelEndpoint", displayName: "Gateway",
    config: { type: "modelEndpoint", endpoint: { baseUrl: "https://gateway.example/v1", apiKinds: ["openai:completions"], headers: { "x-tenant-key": { type: "credential", credentialId: "tracker" } } } },
    hasSecret: true, status: "active", createdAtMs: 1, updatedAtMs: 1,
  };
  const tracker = { credentialId: "tracker", providerId: "static", providerKind: "staticToken", displayName: "Gateway tenant key", status: "active", exposure: "brokered", hasSecret: false };
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path, body) => {
    if (path.endsWith("/secrets")) return { providers: [gateway], credentials: [tracker] };
    return implementation(method, path, body);
  });
  await show();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Details for Gateway"]')!.click());
  await settleQueries(client);
  const note = document.body.querySelector('[role="dialog"] [data-slot="info-box"][data-tone="warning"]')!;
  expect(note.textContent).toBe("Credential Gateway tenant key has no value yet. Set it under Credentials");
  expect(note.querySelector("a")?.getAttribute("href")).toBe("/u/test/credentials");
});

const keylessGateway = {
  providerId: "gateway", providerRowId: "model:gateway", usableForModels: true, providerKind: "modelApiKey", displayName: "Gateway",
  config: { type: "modelApiKey", endpoint: { baseUrl: "https://gateway.example/v1", apiKinds: ["openai:completions"] } },
  hasSecret: false, status: "active", createdAtMs: 1, updatedAtMs: 1,
};
const keylessOpenAi = {
  providerId: "openai", providerRowId: "model:openai", usableForModels: true, providerKind: "modelApiKey", displayName: "OpenAI production",
  config: { type: "modelApiKey", endpoint: null }, hasSecret: false, status: "active", createdAtMs: 1, updatedAtMs: 1,
};

/// The two API-key providers above, declared without their keys; discovery
/// reports them missing, as the runtime does, and a put stores the key.
function withKeylessProviders() {
  const providers: Record<string, unknown>[] = [keylessGateway, keylessOpenAi];
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path, body) => {
    if (path.endsWith("/secrets")) return { providers: [...providers], credentials: [] };
    if (path.endsWith("/models")) {
      return { models: [], providers: providers.map((provider) => ({
        providerId: provider.providerId, apiKinds: ["openai:completions"], error: null,
        credential: provider.hasSecret ? "configured" : "missing", credentialSource: "universe",
      })) };
    }
    if (path.endsWith("/integrations/model-keys")) {
      const index = providers.findIndex((provider) => provider.providerId === body.provider);
      providers[index] = { ...providers[index], hasSecret: true };
      return providers[index];
    }
    return implementation(method, path, body);
  });
}

function rowOf(name: string) {
  return [...container.querySelectorAll("table:has(thead) tbody tr")].find((row) => row.textContent?.includes(name))!;
}
function callout() {
  return container.querySelector<HTMLElement>('[data-slot="info-box"][data-tone="warning"]');
}
/// The callout's buttons read "Set key" too, so the form's is found in the dialog.
async function submitDialog(label: string) {
  const node = [...document.body.querySelectorAll<HTMLButtonElement>('[role="dialog"] button')].find((candidate) => candidate.textContent?.trim() === label)!;
  await act(async () => node.click());
  await settleQueries(client, { minSteps: 4 });
}
async function typePassword(value: string) {
  const input = document.body.querySelector<HTMLInputElement>('[role="dialog"] input[type="password"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

it("marks API-key providers without a key and lists them above the providers", async () => {
  withKeylessProviders();
  await show();
  expect(rowOf("Gateway").textContent).toContain("No API key yet");
  expect(rowOf("OpenAI production").textContent).toContain("No API key yet");
  const box = callout()!;
  expect(box.textContent).toContain("2 model providers need an API key");
  expect(box.textContent).toContain("Sessions that use one fail until its key is set.");
  expect([...box.querySelectorAll("button")].map((node) => node.getAttribute("aria-label")))
    .toEqual(["Set key for Gateway", "Set key for OpenAI production"]);
});

it("sets the first key of a built-in provider from the callout and keeps its settings", async () => {
  withKeylessProviders();
  await show();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Set key for OpenAI production"]')!.click());
  await settleQueries(client);
  const dialog = document.body.querySelector('[role="dialog"]')!;
  expect(dialog.textContent).toContain("This provider has no API key yet; sessions using it fail until one is set.");
  expect(dialog.textContent).not.toContain("Saving replaces the current key.");
  expect(button("Replace key")).toBeUndefined();
  await typePassword("sk-first");
  await submitDialog("Set key");
  const put = mocks.api.mock.calls.find(([, path]) => String(path).endsWith("/integrations/model-keys"))!;
  expect(put[2]).toEqual({ provider: "openai", secret: "sk-first", replace: true, displayName: "OpenAI production" });
  expect(callout()?.textContent).toContain("1 model provider needs an API key");
  expect(rowOf("OpenAI production").textContent).not.toContain("No API key yet");
});

it("sets the key of a compatible provider from the callout and requires one", async () => {
  withKeylessProviders();
  await show();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Set key for Gateway"]')!.click());
  await settleQueries(client);
  const dialog = document.body.querySelector('[role="dialog"]')!;
  expect(dialog.textContent).toContain("This provider has no API key yet");
  expect(dialog.querySelector('label[for="compatible-provider-key"]')?.textContent).toBe("API key");
  await submitDialog("Set key");
  expect(dialog.textContent).toContain("paste the API key; this provider authenticates with one");
  expect(mocks.api.mock.calls.some(([, path]) => String(path).endsWith("/integrations/model-keys"))).toBe(false);
  await typePassword("gateway-key");
  await submitDialog("Set key");
  const put = mocks.api.mock.calls.find(([, path]) => String(path).endsWith("/integrations/model-keys"))!;
  expect(put[2]).toMatchObject({ provider: "gateway", secret: "gateway-key", replace: true, endpoint: { baseUrl: "https://gateway.example/v1", apiKinds: ["openai:completions"] } });
});

it("says a provider without a key has no models yet instead of a discovery failure", async () => {
  withKeylessProviders();
  await show();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Details for Gateway"]')!.click());
  await settleQueries(client);
  const dialog = document.body.querySelector('[role="dialog"]')!;
  expect(dialog.textContent).toContain("No API key yet. Models are listed once a key is set.");
  expect(dialog.textContent).not.toContain("Model discovery failed");
  expect([...dialog.querySelectorAll("button")].map((node) => node.textContent)).toContain("Set key");
  expect(button("Edit provider")).toBeUndefined();
});

it("shows a reader which providers need a key without offering to set it", async () => {
  withKeylessProviders();
  mocks.role = "viewer";
  await show();
  expect(rowOf("Gateway").textContent).toContain("No API key yet");
  expect(callout()?.textContent).toContain("2 model providers need an API key");
  expect(callout()?.querySelector("button")).toBeNull();
});

it("saves a keyed compatible provider's settings without asking for its key again", async () => {
  withKeylessProviders();
  await show();
  // Give Gateway its key first, then edit its settings.
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Set key for Gateway"]')!.click());
  await settleQueries(client);
  await typePassword("gateway-key");
  await submitDialog("Set key");
  mocks.api.mockClear();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Details for Gateway"]')!.click());
  await settleQueries(client);
  await act(async () => button("Edit provider")!.click());
  const dialog = document.body.querySelector('[role="dialog"]')!;
  expect(dialog.querySelector('label[for="compatible-provider-key"]')?.textContent).toBe("API key");
  expect(dialog.querySelector<HTMLInputElement>("#compatible-provider-key")?.placeholder).toBe("Leave empty to keep the current key");
  await submitDialog("Save provider");
  const put = mocks.api.mock.calls.find(([, path]) => String(path).endsWith("/integrations/model-keys"))!;
  expect(put[2]).toMatchObject({ provider: "gateway", replace: true });
  expect(put[2]).not.toHaveProperty("secret");
});

const TEAM = "6c696768-7473-4065-8064-0000000000a1";
const sharedOpenAi = {
  providerId: "openai", providerRowId: "model:openai", usableForModels: true, providerKind: "modelApiKey", displayName: "Team OpenAI",
  config: { type: "modelApiKey", endpoint: null }, hasSecret: true, status: "active", vault: TEAM, bindable: false, createdAtMs: 1, updatedAtMs: 1,
};
/// A universe with a shared vault, Team, whose OpenAI provider it uses, and
/// optionally a provider of its own.
function withSharedVault(own: Record<string, unknown>[] = []) {
  const implementation = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path, body) => {
    if (path.endsWith("/secrets")) return { providers: own, credentials: [], shared: { providers: [sharedOpenAi], credentials: [] } };
    if (path.endsWith("/vaults")) return { vaults: [{ vaultId: "universe", own: true, position: 0, handle: null, displayName: null }, { vaultId: TEAM, own: false, position: 1, handle: "team", displayName: "Team" }] };
    return implementation(method, path, body);
  });
}

it("shows a provider from a shared vault with its vault and nothing to change it with", async () => {
  withSharedVault();
  await show();
  expect(rowOf("Team OpenAI").textContent).toContain("Shared from vault Team");
  expect(container.textContent).toContain("Adding your own provider with the same ID replaces the shared one in this universe.");
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Details for Team OpenAI"]')!.click());
  await settleQueries(client);
  const dialog = document.body.querySelector('[role="dialog"]')!;
  expect(dialog.querySelector('[data-slot="info-box"]')?.textContent).toContain("Shared from vault TeamA Platform Admin manages it; it cannot be changed here.");
  expect(dialog.textContent).toContain("Available models");
  expect(button("Replace key")).toBeUndefined();
  expect(button("Set key")).toBeUndefined();
  expect(button("Edit provider")).toBeUndefined();
  expect(button("Remove key")).toBeUndefined();
  expect(button("Remove provider")).toBeUndefined();
  expect(mocks.api.mock.calls.filter(([method]) => method !== "GET")).toEqual([]);
});

it("lists the universe's own provider instead of a shared one with the same ID, and still lets one be added", async () => {
  withSharedVault([{ ...sharedOpenAi, displayName: "Our OpenAI", vault: "universe" }]);
  await show();
  const rows = [...container.querySelectorAll("table:has(thead) tbody tr")].map((row) => row.textContent ?? "");
  expect(rows).toHaveLength(1);
  expect(rows[0]).toContain("Our OpenAI");
  expect(rows[0]).not.toContain("Shared from");
  expect(button("Add provider")).toBeDefined();
});

it("offers a model endpoint's headers only the universe's own credentials", async () => {
  await show("/?add=openAiCompatible");
  expect(mocks.api.mock.calls.some(([, path]) => path === "/api/ui/universes/universe/credentials?scope=own")).toBe(true);
  expect(mocks.api.mock.calls.some(([, path]) => String(path).endsWith("/credentials"))).toBe(false);
});
