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
import { newSessionDraftKey } from "@/lib/sessions/draft";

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
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  window.localStorage.clear();
  mocks.role = "contributor";
  mocks.externalSessions = false;
  mocks.defaultProfileId = null;
  defaults = { revision: 1, agentRun: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6-sol" }, speechToText: null };
  mocks.api.mockReset().mockImplementation(async (method: string, path: string) => {
    if (path.includes("/sessions?")) return { sessions };
    if (path.endsWith("/models/defaults")) return defaults;
    if (path.endsWith("/models")) return { models: [], apiKinds: [] };
    if (path.includes("/environments?")) return { environments: [], nextAfter: null };
    if (path.endsWith("/workspaces") || path.endsWith("/mcp-servers")) return [];
    if (path.endsWith("/profiles")) return [{ profileId: "custom", displayName: "Custom model" }];
    if (path.endsWith("/profiles/custom")) return { profileId: "custom", config: { model: { providerId: "anthropic", apiKind: "anthropic:messages", model: "profile-model" } } };
    if (method === "POST" && path.endsWith("/sessions")) return { id: "created" };
    if (method === "POST" && path.endsWith("/sessions/created/messages")) return { run: { id: "first", status: "running" } };
    throw new Error(`Unexpected request: ${path}`);
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  await settings.flush();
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
  expect(container.querySelector('[aria-label="New session composer"]')).toBeNull();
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

const draftKey = newSessionDraftKey("universe", "user");
const message = () => container.querySelector<HTMLTextAreaElement>('textarea[aria-label="Message"]')!;
const send = () => container.querySelector<HTMLButtonElement>('button[aria-label="Send message"]')!;
const settingsButton = () => container.querySelector<HTMLButtonElement>('button[aria-label="Session settings"]');
const externalSwitch = () => container.querySelector<HTMLElement>('[aria-label="External agent"]');
const button = (parent: HTMLElement, text: string) => [...parent.querySelectorAll("button")].find((item) => item.textContent === text)!;
const posts = () => mocks.api.mock.calls.filter(([method]) => method === "POST");

async function openCreate() {
  await show();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="New session"]')!.click());
  await settleQueries(client);
  const view = container.querySelector<HTMLElement>('[aria-label="New session composer"]');
  expect(view).not.toBeNull();
  return view!;
}

async function type(input: HTMLTextAreaElement | HTMLInputElement, text: string) {
  await act(async () => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(input), "value")!.set!.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

async function submit(expectedSetup: object) {
  const text = message().value;
  expect(posts()).toHaveLength(0);
  expect(send().disabled).toBe(false);
  await act(async () => send().click());
  await settleQueries(client);
  const requests = posts();
  const submissionId = requests[0]?.[2]?.submissionId;
  expect(submissionId).toEqual(expect.any(String));
  expect(requests).toEqual([
    ["POST", "/api/ui/universes/universe/sessions", { ...expectedSetup, submissionId }],
    ["POST", "/api/ui/universes/universe/sessions/created/messages", { text, submissionId }],
  ]);
}

async function choose(select: HTMLSelectElement, value: string) {
  await act(async () => {
    select.value = value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await settleQueries(client);
}

async function openSettings() {
  await act(async () => settingsButton()!.click());
  await settleQueries(client);
  const modal = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
  expect(modal.querySelector("h2")?.textContent).toBe("Session settings");
  return modal;
}

async function toggleExternal() {
  await act(async () => externalSwitch()!.click());
  await settleQueries(client);
}

const noProfile = { profile: { kind: "inline", profile: {} } };

it("previews the universe model and waits for the first message before creating a session", async () => {
  const view = await openCreate();
  expect(document.body.querySelector('[role="dialog"]')).toBeNull();
  expect(container.querySelector('header [data-meta-item="sharing"]')?.getAttribute("aria-label")).toBe("Private");
  expect(view.querySelector('input[type="text"]')).toBeNull();
  expect(view.textContent).toContain("gpt-6-sol");
  expect(send().disabled).toBe(true);
  await type(message(), "Investigate the failing checks");
  const draft = container.querySelector<HTMLAnchorElement>('li a[href$="?new=session"]')!;
  expect(draft.textContent).toContain("New session");
  expect(draft.textContent).toContain("Draft");
  await act(async () => { draft.focus(); draft.click(); });
  expect(document.activeElement).toBe(message());
  expect(message().value).toBe("Investigate the failing checks");
  await submit(noProfile);
});

it("uploads a drop anywhere in the pane and waits for it before starting a session from just the attachment", async () => {
  const view = await openCreate();
  const fallback = mocks.api.getMockImplementation()!;
  let finish!: (value: unknown) => void;
  mocks.api.mockImplementation(async (method: string, path: string, ...args) => {
    if (method === "POST" && path.endsWith("/attachments")) return new Promise((resolve) => { finish = resolve; });
    return fallback(method, path, ...args);
  });
  const file = new File(["draft"], "plan.md", { type: "text/markdown" });
  const drop = new Event("drop", { bubbles: true, cancelable: true });
  Object.defineProperty(drop, "dataTransfer", { value: { types: ["Files"], files: [file] } });
  await act(async () => view.dispatchEvent(drop));
  await settleQueries(client);
  expect(drop.defaultPrevented).toBe(true);
  expect(posts().map(([, path]) => path)).toEqual(["/api/ui/universes/universe/attachments"]);
  await act(async () => message().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
  expect(posts()).toHaveLength(1);
  const blobRef = `sha256:${"f".repeat(64)}`;
  await act(async () => finish({ blobs: [{ blobRef }] }));
  await settleQueries(client);
  const submissionId = posts()[1]?.[2]?.submissionId;
  expect(submissionId).toEqual(expect.any(String));
  expect(posts().slice(1)).toEqual([
    ["POST", "/api/ui/universes/universe/sessions", { ...noProfile, submissionId }],
    ["POST", "/api/ui/universes/universe/sessions/created/messages", {
      text: "", submissionId, attachments: [{ blobRef, mime: "text/markdown", kind: "document", name: "plan.md" }],
    }],
  ]);
  expect(settings.get(SETTINGS.composerAttachments(draftKey))).toEqual([]);
});

it("blocks creation without a default but allows a profile's own model", async () => {
  defaults.agentRun = null;
  const view = await openCreate();
  await type(message(), "Review the report");
  expect(send().disabled).toBe(true);
  await choose(view.querySelector("select")!, "custom");
  expect(view.textContent).toContain("profile-model");
  await submit({ profile: { kind: "named", profileId: "custom" } });
});

it("starts from the universe's default profile and lets a member choose their own over it", async () => {
  mocks.defaultProfileId = "custom";
  const view = await openCreate();
  const select = view.querySelector("select")!;
  expect(select.value).toBe("custom");
  expect(button(view, "Make this my default")).toBeUndefined();
  await choose(select, "");
  await act(async () => button(view, "Make this my default").click());
  expect(settings.get(SETTINGS.defaultSessionProfile("universe"))).toEqual({ profileId: null });
  expect(button(view, "Make this my default")).toBeUndefined();
  await type(message(), "Hello");
  await submit(noProfile);
  await show(<div />);
  expect((await openCreate()).querySelector("select")!.value).toBe("");
});

it("starts without a profile when the default one was deleted", async () => {
  mocks.defaultProfileId = "gone";
  const view = await openCreate();
  expect(view.querySelector("select")!.value).toBe("");
  await type(message(), "Hello");
  await submit(noProfile);
});

it("offers contributors only default or saved-profile creation", async () => {
  mocks.externalSessions = true;
  const view = await openCreate();
  expect(view.querySelector("select")).not.toBeNull();
  expect(settingsButton()).toBeNull();
  expect(externalSwitch()).toBeNull();
});

it("offers operators native creation while external sessions are switched off", async () => {
  mocks.role = "operator";
  await openCreate();
  expect(settingsButton()).not.toBeNull();
  expect(externalSwitch()).toBeNull();
  expect(mocks.api.mock.calls.some(([, path]) => String(path).endsWith("/agents"))).toBe(false);
  await type(message(), "Start work");
  await submit(noProfile);
});

it("keeps the draft, selected profile and customized setup across navigation until the first send", async () => {
  mocks.role = "operator";
  const view = await openCreate();
  await type(message(), "Read the latest design");
  await choose(view.querySelector("select")!, "custom");
  const modal = await openSettings();
  await type(modal.querySelector<HTMLTextAreaElement>('[aria-label="Custom instructions"]')!, "Write in French");
  await act(async () => button(modal, "Apply setup").click());
  await show(<div />);
  await settings.flush();
  const restored = await openCreate();
  expect(restored.querySelector("select")!.value).toBe("custom");
  expect(message().value).toBe("Read the latest design");
  await submit({ profile: { kind: "inline", profile: {
    config: { model: { providerId: "anthropic", apiKind: "anthropic:messages", model: "profile-model" } },
    instructions: { type: "text", text: "Write in French" },
  } } });
  expect(settings.get(SETTINGS.newSessionSetup(draftKey))).toMatchObject({ profileId: null, inline: null });
  expect(settings.get(SETTINGS.composerDraft(draftKey))).toBe("");
});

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
  const view = await openCreate();
  await type(message(), "Check the build");
  expect(externalSwitch()?.getAttribute("aria-checked")).toBe("false");
  expect(send().disabled).toBe(true);
  await toggleExternal();
  expect(externalSwitch()?.getAttribute("aria-checked")).toBe("true");
  expect(view.textContent).not.toContain("Offline machine");
  expect([...view.querySelectorAll("select")].map((select) => select.value)).toEqual(["dev box", "codex"]);
  expect(send().disabled).toBe(false);
  const modal = await openSettings();
  await type(modal.querySelector<HTMLInputElement>("#agent-cwd")!, "/workspace");
  await act(async () => button(modal, "Apply setup").click());
  expect(message().value).toBe("Check the build");
  await submit({ engine: { type: "external", environmentId: "dev box", agentId: "codex", cwd: "/workspace" } });
});

it("discovers a sleeping environment only after explicit selection", async () => {
  mocks.role = "operator";
  mocks.externalSessions = true;
  environmentCatalog();
  const view = await openCreate();
  await toggleExternal();
  expect(view.textContent).toContain("Sleeping machine · suspended (wakes on selection)");
  const reads = () => mocks.api.mock.calls.filter(([, path]) => String(path).endsWith("/environments/sleeping/agents"));
  expect(reads()).toHaveLength(0);
  await choose(view.querySelector("select")!, "sleeping");
  expect(reads()).toHaveLength(1);
  await type(message(), "Check the build");
  await submit({ engine: { type: "external", environmentId: "sleeping", agentId: "codex" } });
});

it("clears the old selection when an environment advertises no agents", async () => {
  mocks.role = "operator";
  mocks.externalSessions = true;
  environmentCatalog();
  const view = await openCreate();
  await type(message(), "Check the build");
  await toggleExternal();
  expect(send().disabled).toBe(false);
  await choose(view.querySelector("select")!, "empty");
  expect(send().disabled).toBe(true);
  expect(view.textContent).toContain("This environment advertises no agents.");
  const selections = () => [...view.querySelectorAll("select")].map((select) => select.value);
  expect(selections()).toEqual(["empty"]);
  await choose(view.querySelector("select")!, "dev box");
  expect(selections()).toEqual(["dev box", "codex"]);
  expect(send().disabled).toBe(false);
  await toggleExternal();
  expect(send().disabled).toBe(false);
  expect(view.querySelector("select")!.value).toBe("");
  expect(message().value).toBe("Check the build");
  expect(posts()).toHaveLength(0);
});

it("offers operators bulk close for their own and shared sessions", async () => {
  mocks.role = "operator";
  await show();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Select sessions"]')!.click());
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Select all listed sessions"]')!.click());
  expect([...container.querySelectorAll("button")].some((button) => button.textContent === "Close 2")).toBe(true);
  expect([...container.querySelectorAll("button")].find((button) => button.textContent?.startsWith("Delete"))?.disabled).toBe(true);
});

it("keeps a partial bulk result and identifies only the sessions that failed", async () => {
  mocks.role = "operator";
  const fallback = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method: string, path: string) => {
    if (method === "POST" && path.endsWith("/other/close")) throw new Error("Permission changed");
    if (method === "POST" && path.endsWith("/own/close")) return {};
    if (path.includes("/sessions?")) return { sessions: sessions.map(session => ({ ...session, displayName: `Task ${session.id}` })) };
    return fallback(method, path);
  });
  await show();
  const click = async (parent: Element, name: string) => {
    const target = [...parent.querySelectorAll<HTMLElement>('button, [role="checkbox"]')].find(button =>
      button.getAttribute("aria-label") === name || button.textContent === name);
    expect(target, name).toBeDefined();
    await act(async () => target!.click());
    await act(async () => { await vi.advanceTimersByTimeAsync(20); });
  };
  await click(container, "Select sessions");
  await click(container, "Select all listed sessions");
  await click(container, "Close 2");
  await click(document.querySelector('[role="alertdialog"]')!, "Close 2 sessions");
  expect(container.textContent).toContain("Closed 1 session, 1 failed.");
  await click(container, "View failures");
  const dialog = document.querySelector('[role="alertdialog"]')!;
  expect(dialog.textContent).toContain("Task other");
  expect(dialog.textContent).toContain("Permission changed");
  expect(dialog.textContent).not.toContain("Task own");
  await click(dialog, "Close");
  expect(container.textContent).toContain("View failures");
  expect(mocks.api.mock.calls.filter(([method]) => method === "POST")).toHaveLength(2);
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


it.each([true, false])("keeps inherited-model validation when switching profiles (default available: %s)", async (hasDefault) => {
  if (!hasDefault) defaults.agentRun = null;
  client.setQueryData(["profile", "universe", "custom"], { profileId: "custom" });
  client.setQueryDefaults(["profile", "universe", "custom"], { staleTime: Infinity });
  const view = await openCreate();
  await type(message(), "Review my changes");
  for (const profile of ["custom", ""]) {
    await choose(view.querySelector("select")!, profile);
    expect(send().disabled).toBe(!hasDefault);
    expect(view.textContent!.includes("gpt-6-sol")).toBe(hasDefault);
  }
});

async function showExternalSession(role: "operator" | "viewer", activity: "idle" | "working" = "idle") {
  mocks.role = role;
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
