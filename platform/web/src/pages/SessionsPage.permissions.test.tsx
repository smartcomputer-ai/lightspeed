// @vitest-environment jsdom
import { act, Children, isValidElement, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { organizationActions, universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { SessionDetail, SessionsPage } from "./SessionsPage";
import { PermissionIdentityProvider } from "@/lib/permissions";
import type { ModelDefaults } from "@/api";
import { settleQueries } from "@/test/settle-queries";
import { SETTINGS, settings } from "@/lib/settings";

const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "contributor", externalSessions: false, defaultProfileId: null as string | null }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({
  useFeature: (key: string) => key === "externalSessions" && mocks.externalSessions,
  useActiveUniverse: () => ({ universe: { id: "universe", role: mocks.role, actions: [...universeActions([mocks.role as never])], defaultProfileId: mocks.defaultProfileId }, handle: "universe", isLoading: false }),
}));
vi.mock("@/components/provider-readiness-banner", () => ({ ProviderReadinessBanner: () => null }));
vi.mock("@/components/ui/select", () => {
  // Exercise the page's selection behavior without popup positioning in jsdom.
  const SelectItem = () => null;
  const Select = ({ value, onValueChange, children }: { value: string; onValueChange: (value: string) => void; children: ReactNode }) => {
    const options = (nodes: ReactNode): ReactNode => Children.map(nodes, (node) => {
      if (!isValidElement<{ value?: string; children?: ReactNode }>(node)) return null;
      return node.type === SelectItem ? <option value={node.props.value}>{node.props.children}</option> : options(node.props.children);
    });
    return <select value={value} onChange={(event) => onValueChange(event.target.value)}>{options(children)}</select>;
  };
  return { Select, SelectItem, SelectContent: () => null, SelectTrigger: () => null, SelectValue: () => null };
});
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
let defaults: ModelDefaults;
const sessions = [
  { id: "own", access: { visibility: "restricted", createdBy: { kind: "actor", id: "user" } } },
  { id: "other", access: { visibility: "universe", createdBy: { kind: "actor", id: "someone" } } },
].map((session) => ({ ...session, displayName: session.id, lifecycleStatus: "open", lifecycleControlled: false, createdAtMs: 0, updatedAtMs: 0, retention: { rootSessionId: session.id } }));
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  window.localStorage.clear();
  mocks.role = "contributor";
  mocks.externalSessions = false;
  mocks.defaultProfileId = null;
  defaults = { revision: 1, agentRun: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6-sol" }, speechToText: null };
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (path.includes("/sessions?")) return { sessions };
    if (path.endsWith("/models/defaults")) return defaults;
    if (path.endsWith("/profiles")) return [{ profileId: "custom", displayName: "Custom model" }];
    if (path.endsWith("/profiles/custom")) return { profileId: "custom", config: { model: { providerId: "anthropic", apiKind: "anthropic:messages", model: "profile-model" } } };
    if (method === "POST" && path.endsWith("/sessions")) return { id: "created" };
    throw new Error(`Unexpected request: ${path}`);
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  await settings.set(SETTINGS.defaultSessionProfile("universe"), null);
  client.clear();
  container.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});
async function show(page = <SessionsPage />) {
  await act(async () => root.render(<QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}><MemoryRouter>{page}</MemoryRouter></PermissionIdentityProvider></QueryClientProvider>));
  await act(async () => { await vi.advanceTimersByTimeAsync(5); });
  await act(async () => { await vi.advanceTimersByTimeAsync(5); });
}
it("keeps the session list readable without showing create or bulk controls to a viewer", async () => {
  mocks.role = "viewer";
  await show();
  expect(container.textContent).toContain("own");
  expect(container.textContent).toContain("other");
  expect(container.querySelector('[aria-label="New session"]')).toBeNull();
  expect(container.querySelector('[aria-label="Select sessions"]')).toBeNull();
});
it("leaves managed work to its manager unless asked", async () => {
  await show();
  const listed = mocks.api.mock.calls.map(([, path]) => String(path)).find((path) => path.includes("/sessions?"));
  expect(listed).toContain("lifecycleControlled=false");
});
it("marks shared work in the list and leaves private work unmarked", async () => {
  await show();
  const rows = [...container.querySelectorAll("a")].filter((link) => link.textContent?.includes("own") || link.textContent?.includes("other"));
  expect(rows.find((row) => row.textContent?.includes("own"))?.querySelector('[aria-label="Shared"]')).toBeNull();
  expect(rows.find((row) => row.textContent?.includes("other"))?.querySelector('[aria-label="Shared"]')).not.toBeNull();
});
it("offers contributor bulk close only for their unshared sessions", async () => {
  await show();
  expect(container.querySelector('[aria-label="New session"]')).not.toBeNull();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Select sessions"]')!.click());
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Select all listed sessions"]')!.click());
  expect(container.textContent).toContain("2 selected");
  expect([...container.querySelectorAll("button")].some((button) => button.textContent === "Close 1")).toBe(true);
});

async function openCreate() {
  await show();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="New session"]')!.click());
  await settleQueries(client, { minSteps: 4 });
  return document.body.querySelector<HTMLElement>('[role="dialog"]')!;
}

it("previews the universe route while leaving default resolution to session creation", async () => {
  const dialog = await openCreate();
  expect(dialog.textContent).toContain("Universe default: OpenAI · gpt-6-sol");
  await act(async () => [...dialog.querySelectorAll("button")].find((button) => button.textContent === "Create")!.click());
  const created = mocks.api.mock.calls.find(([method]) => method === "POST");
  expect(created?.[2]).toEqual({ profile: { kind: "inline", profile: {} } });
});

it("blocks creation without a default but allows a profile's own model", async () => {
  defaults.agentRun = null;
  const dialog = await openCreate();
  const create = () => [...dialog.querySelectorAll("button")].find((button) => button.textContent === "Create")!;
  expect(dialog.textContent).toContain("Universe default: Not selected");
  expect(create().disabled).toBe(true);
  await act(async () => {
    const select = dialog.querySelector("select")!;
    select.value = "custom";
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(dialog.textContent).toContain("Profile model: Anthropic · profile-model");
  expect(create().disabled).toBe(false);
  await act(async () => create().click());
  expect(mocks.api.mock.calls.find(([method]) => method === "POST")?.[2]).toEqual({ profile: { kind: "named", profileId: "custom" } });
});

it("starts from the universe's default profile and lets a member choose their own over it", async () => {
  mocks.defaultProfileId = "custom";
  const dialog = await openCreate();
  const select = dialog.querySelector("select")!;
  expect(select.value).toBe("custom");
  expect(dialog.textContent).toContain("This universe's default for new sessions.");
  await act(async () => {
    select.value = "";
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await act(async () => [...dialog.querySelectorAll("button")].find((button) => button.textContent === "Make this my default")!.click());
  expect(settings.get(SETTINGS.defaultSessionProfile("universe"))).toEqual({ profileId: null });
  expect(dialog.textContent).toContain("Your default for new sessions.");
  await act(async () => [...dialog.querySelectorAll("button")].find((button) => button.textContent === "Create")!.click());
  expect(mocks.api.mock.calls.find(([method]) => method === "POST")?.[2]).toEqual({ profile: { kind: "inline", profile: {} } });
});

it("starts without a profile when the default one was deleted", async () => {
  mocks.defaultProfileId = "gone";
  const dialog = await openCreate();
  expect(dialog.querySelector("select")!.value).toBe("");
  expect(dialog.textContent).not.toContain("default for new sessions");
  await act(async () => [...dialog.querySelectorAll("button")].find((button) => button.textContent === "Create")!.click());
  expect(mocks.api.mock.calls.find(([method]) => method === "POST")?.[2]).toEqual({ profile: { kind: "inline", profile: {} } });
});

it("offers contributors only default or saved-profile creation", async () => {
  mocks.externalSessions = true;
  const dialog = await openCreate();
  expect(dialog.textContent).toContain("choose an existing profile");
  expect(dialog.textContent).not.toContain("Customize setup");
  expect(dialog.textContent).not.toContain("External Agent");
});

it("offers operators native creation while external sessions are switched off", async () => {
  mocks.role = "operator";
  const dialog = await openCreate();
  expect(dialog.textContent).toContain("Customize setup");
  expect(dialog.querySelector('[aria-label="Session engine"]')).toBeNull();
  expect(dialog.textContent).not.toContain("External Agent");
  expect(mocks.api.mock.calls.some(([, path]) => String(path).endsWith("/agents"))).toBe(false);
  await act(async () => button(dialog, "Create").click());
  expect(mocks.api.mock.calls.find(([method]) => method === "POST")?.[2]).toEqual({ profile: { kind: "inline", profile: {} } });
});

const button = (dialog: HTMLElement, text: string) => [...dialog.querySelectorAll("button")].find((item) => item.textContent === text)!;

async function choose(select: HTMLSelectElement, value: string) {
  await act(async () => {
    select.value = value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await settleQueries(client);
}

function environmentCatalog() {
  const fallback = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method: string, path: string, ...args) => {
    if (path.includes("/environments?")) return { environments: [
      { environmentId: "dev box", displayName: "Build machine", status: "ready" },
      { environmentId: "empty", displayName: "Empty machine", status: "ready" },
      { environmentId: "sleeping", displayName: "Sleeping machine", status: "suspended", source: { type: "provisioned" } },
      { environmentId: "offline", displayName: "Offline machine", status: "away", source: { type: "registered" } },
    ], nextAfter: null };
    if (path.endsWith("/environments/dev%20box/agents") || path.endsWith("/environments/sleeping/agents")) return { agents: [
      { agentId: "codex", displayName: "Codex", driver: "acp" },
      { agentId: "other", displayName: "Other peer", driver: "other" },
    ] };
    if (path.endsWith("/environments/empty/agents")) return { agents: [] };
    return fallback(method, path, ...args);
  });
}

it("starts an advertised environment agent without a core model or profile", async () => {
  mocks.role = "operator";
  mocks.externalSessions = true;
  defaults.agentRun = null;
  environmentCatalog();
  const dialog = await openCreate();
  expect(button(dialog, "Lightspeed").getAttribute("aria-pressed")).toBe("true");
  expect(button(dialog, "External Agent").getAttribute("aria-pressed")).toBe("false");
  expect(button(dialog, "Create").disabled).toBe(true);
  await act(async () => button(dialog, "External Agent").click());
  await settleQueries(client);
  expect(button(dialog, "Lightspeed").getAttribute("aria-pressed")).toBe("false");
  expect(button(dialog, "External Agent").getAttribute("aria-pressed")).toBe("true");
  expect(dialog.textContent).not.toContain("Offline machine");
  expect(dialog.textContent).not.toContain("Profile");
  expect(button(dialog, "Create").disabled).toBe(true);
  await choose(dialog.querySelector("select")!, "dev box");
  expect(dialog.textContent).toContain("Codex");
  await choose(dialog.querySelectorAll("select")[1]!, "codex");
  expect(button(dialog, "Create").disabled).toBe(false);
  const input = dialog.querySelector<HTMLInputElement>("#agent-cwd")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, "/workspace");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => button(dialog, "Create").click());
  expect(mocks.api.mock.calls.find(([method]) => method === "POST")?.[2]).toEqual({
    engine: { type: "external", environmentId: "dev box", agentId: "codex", cwd: "/workspace" },
  });
});

it("discovers a sleeping environment only after explicit selection", async () => {
  mocks.role = "operator";
  mocks.externalSessions = true;
  environmentCatalog();
  const dialog = await openCreate();
  await act(async () => button(dialog, "External Agent").click());
  await settleQueries(client);
  expect(dialog.textContent).toContain("Sleeping machine · suspended (wakes on selection)");
  const reads = () => mocks.api.mock.calls.filter(([, path]) => String(path).endsWith("/environments/sleeping/agents"));
  expect(reads()).toHaveLength(0);
  await choose(dialog.querySelector("select")!, "sleeping");
  expect(reads()).toHaveLength(1);
  await choose(dialog.querySelectorAll("select")[1]!, "codex");
  await act(async () => button(dialog, "Create").click());
  expect(mocks.api.mock.calls.find(([method]) => method === "POST")?.[2]).toEqual({
    engine: { type: "external", environmentId: "sleeping", agentId: "codex" },
  });
});

it("clears the old selection when an environment advertises no agents", async () => {
  mocks.role = "operator";
  mocks.externalSessions = true;
  environmentCatalog();
  const dialog = await openCreate();
  await act(async () => button(dialog, "External Agent").click());
  await settleQueries(client);
  await choose(dialog.querySelector("select")!, "dev box");
  await choose(dialog.querySelectorAll("select")[1]!, "codex");
  await choose(dialog.querySelector("select")!, "empty");
  expect(button(dialog, "Create").disabled).toBe(true);
  expect(dialog.textContent).toContain("This environment advertises no agents.");
  await act(async () => button(dialog, "Lightspeed").click());
  expect(button(dialog, "Create").disabled).toBe(false);
  expect(dialog.textContent).toContain("Profile");
});

it("offers operators bulk close for their own and shared sessions", async () => {
  mocks.role = "operator";
  await show();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Select sessions"]')!.click());
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Select all listed sessions"]')!.click());
  expect([...container.querySelectorAll("button")].some((button) => button.textContent === "Close 2")).toBe(true);
  expect([...container.querySelectorAll("button")].find((button) => button.textContent?.startsWith("Delete"))?.disabled).toBe(true);
});

it("offers operators bulk deletion only for closed shared sessions, including managed history", async () => {
  mocks.role = "operator";
  mocks.api.mockImplementation(async (_method: string, path: string) => {
    if (path.includes("/sessions?")) return { sessions: sessions.map((session) => ({ ...session, lifecycleStatus: "closed", lifecycleControlled: true })) };
    return [];
  });
  await show();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Select sessions"]')!.click());
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Select all listed sessions"]')!.click());
  expect([...container.querySelectorAll("button")].some((button) => button.textContent === "Delete 1" && !button.disabled)).toBe(true);
});


it.each([true, false])("shows the selected profile's resolved model while retaining inherited-model validation (default available: %s)", async (hasDefault) => {
  if (!hasDefault) defaults.agentRun = null;
  client.setQueryData(["profile", "universe", "custom"], { profileId: "custom" });
  client.setQueryDefaults(["profile", "universe", "custom"], { staleTime: Infinity });
  const dialog = await openCreate();
  const selectProfile = async (value: string) => {
    await act(async () => {
      const select = dialog.querySelector("select")!;
      select.value = value;
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  };
  expect(dialog.textContent).toContain("Universe default:");
  await selectProfile("custom");
  expect(dialog.textContent).not.toContain("Universe default:");
  expect(dialog.textContent).toContain(hasDefault
    ? "Profile model: OpenAI · gpt-6-sol"
    : "Profile model: Not selected");
  const create = [...dialog.querySelectorAll("button")].find((button) => button.textContent === "Create")!;
  expect(create.disabled).toBe(!hasDefault);
  await selectProfile("");
  expect(dialog.textContent).toContain("Universe default:");
});

async function showExternalSession(role: "operator" | "viewer", activity: "idle" | "working" = "idle") {
  mocks.role = role;
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  const config = { type: "external", options: { runtime: "vendor-runtime" } };
  const fallback = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method: string, path: string, ...args) => {
    if (path.endsWith("/sessions/own")) {
      return {
        ...sessions[0], engine: "external", externalAgentId: "codex", activeEnvironmentId: "build",
        activity, config, configRevision: 2, runs: [],
      };
    }
    if (path.includes("/environments?")) return { environments: [
      { environmentId: "build", displayName: "Build machine", status: "ready" },
    ], nextAfter: null };
    if (path.endsWith("/config/options")) return {
      config, configRevision: 2, options: [
        { id: "runtime", name: "Runtime", category: "model", type: "select", currentValue: "vendor-runtime",
          options: [{ value: "vendor-runtime", name: "Installed model" }] },
        { id: "trace", name: "Trace files", type: "boolean", currentValue: false },
      ],
    };
    if (path.includes("/sessions?")) return { sessions: [] };
    return fallback(method, path, ...args);
  });
  await show(<SessionDetail universeId="universe" handle="universe" sessionId="own" />);
  await settleQueries(client);
}

function discoveryRequests() {
  return mocks.api.mock.calls.filter(([, path]) => String(path).endsWith("/config/options"));
}

it("shows the agent first and preserves the order of the normal pills on a directly opened external session", async () => {
  await showExternalSession("operator", "working");
  const header = container.querySelector('[data-place="header"][aria-label="Session details"]')!;
  const pills = [...header.querySelectorAll("[data-meta-item]")];
  expect(pills.map((pill) => pill.textContent)).toEqual(["Codex", "Working", "Private", "Build machine"]);
  expect(pills[0]?.querySelector('[data-icon-role="OpenAiLogo"]')).not.toBeNull();
  expect(discoveryRequests()).toHaveLength(0);
});

it("opens the full external settings sheet from the composer's model picker", async () => {
  await showExternalSession("operator");
  expect(discoveryRequests()).toHaveLength(0);
  const picker = container.querySelector<HTMLButtonElement>('button[aria-label^="Model"]')!;
  await act(async () => picker.click());
  await settleQueries(client);
  expect(discoveryRequests()).toHaveLength(1);
  expect(document.body.textContent).not.toContain("Trace files");
  const link = button(document.body, "Session settings…");
  await act(async () => link.click());
  await settleQueries(client);
  const sheet = [...document.body.querySelectorAll<HTMLElement>('[role="dialog"]')]
    .find((dialog) => dialog.querySelector("h2")?.textContent === "Session settings")!;
  expect(sheet).toBeTruthy();
  expect(sheet.textContent).toContain("vendor-runtime");
  expect(discoveryRequests()).toHaveLength(1);
  await act(async () => sheet.querySelector<HTMLButtonElement>('button[aria-label="Agent settings"]')!.click());
  await settleQueries(client);
  expect(sheet.querySelector('[role="switch"]')).not.toBeNull();
  expect(sheet.textContent).toContain("Trace files");
});

it("lets a viewer inspect an external session's saved overrides without waking its agent", async () => {
  await showExternalSession("viewer");
  expect(container.querySelector('button[aria-label^="Model"]')).toBeNull();
  const header = container.querySelector('[data-place="header"][aria-label="Session details"]')!;
  expect([...header.querySelectorAll("[data-meta-item]")].map((pill) => pill.textContent))
    .toEqual(["Codex", "Private", "Build machine"]);
  const agent = container.querySelector<HTMLButtonElement>('button[data-meta-item="external-agent"]')!;
  await act(async () => agent.click());
  await settleQueries(client);
  const sheet = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  expect(sheet.textContent).toContain("vendor-runtime");
  expect(sheet.querySelector('button[aria-label="Agent settings"]')).toBeNull();
  expect(discoveryRequests()).toHaveLength(0);
});
