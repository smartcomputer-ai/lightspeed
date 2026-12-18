// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const { universeActions } = await vi.hoisted(() => import("@lightspeed-ai/platform-shared"));
import { ApiError } from "@/api";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { SETTINGS, settings } from "@/lib/settings";
import { newSessionDraftKey, sessionDraftKey } from "@/lib/sessions/draft";
import { STARSCAPE_FADE_OUT_MS, STARSCAPE_HOLD_MS } from "@/components/starscape/use-starscape-arrival";
import { emptyTranscript } from "@/lib/sessions/transcript";
import { SessionsPage } from "./SessionsPage";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({
  useFeature: () => false,
  useActiveUniverse: () => ({ universe: { id: "universe", role: "contributor", actions: [...universeActions(["contributor"])] }, handle: "universe", isLoading: false }),
}));
vi.mock("@/lib/sessions/tail", () => ({
  useSessionTail: () => ({
    transcript: emptyTranscript(), phase: "live", error: null, reconcileRuns: () => {},
    hasOlder: false, loadingOlder: false, historyError: null, historyRevision: 0, loadOlder: () => {},
  }),
}));
vi.mock("@/components/provider-readiness-banner", () => ({ ProviderReadinessBanner: () => null }));

let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
let location = "";
const session = { id: "kept", displayName: "Kept session", lifecycleStatus: "closed", lifecycleControlled: false, createdAtMs: 0, updatedAtMs: 0, retention: { rootSessionId: "kept" }, access: { visibility: "universe" } };
const lastSession = SETTINGS.lastSession("universe");

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  window.localStorage.clear();
  mocks.api.mockReset().mockImplementation(async (_method: string, path: string) => {
    // The list leaves the closed session out.
    if (path.includes("/sessions?")) return { sessions: [] };
    if (path.endsWith("/sessions/kept")) return session;
    if (path.endsWith("/profiles")) return [];
    if (path.endsWith("/models")) return { models: [], apiKinds: [] };
    if (path.endsWith("/models/defaults")) return { agentRun: { providerId: "openai", apiKind: "openai:responses", model: "test" } };
    if (path.endsWith("/sessions/deleted")) throw new ApiError(404, { error: "session not found" });
    if (path.endsWith("/sessions/unreachable")) throw new ApiError(403, { error: "forbidden" });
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
  client.clear();
  container.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

function Location() {
  const current = useLocation();
  location = current.pathname + current.search;
  return null;
}

async function show(path: string) {
  await act(async () => root.render(
    <QueryClientProvider client={client}><PermissionIdentityProvider userId="user" platformAdmin={false}>
      <MemoryRouter initialEntries={[path]}>
        <Location />
        <Routes>
          <Route path="/u/:handle/sessions" element={<SessionsPage />} />
          <Route path="/u/:handle/sessions/:sessionId" element={<SessionsPage />} />
        </Routes>
      </MemoryRouter>
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  for (let i = 0; i < 3; i++) await act(async () => { await vi.advanceTimersByTimeAsync(10); });
}

it("remembers the session that is open", async () => {
  await show("/u/universe/sessions/kept");
  expect(settings.get(lastSession)).toBe("kept");
  expect(container.querySelector("header h1")?.textContent).toBe("Kept session");
  expect(container.querySelector(".session-title-in")).toBeNull();
});

it("uses a placeholder in the list and header while keeping the preview and optional ID", async () => {
  const unnamed = { ...session, displayName: null, lastMessagePreview: "Check the release" };
  const fallback = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation((method, path) => {
    if (path.includes("/sessions?")) return { sessions: [unnamed] };
    if (path.endsWith("/sessions/kept")) return unnamed;
    return fallback(method, path);
  });
  await show("/u/universe/sessions/kept");
  const row = () => container.querySelector('li a[href$="/sessions/kept"]')!;
  expect(row().textContent).toContain("New session");
  expect(row().textContent).toContain("Check the release");
  expect(row().textContent).not.toContain("kept");
  expect(row().querySelector('[title="kept"]')).not.toBeNull();
  expect(container.querySelector("header h1")?.textContent).toBe("New session");
  expect(document.title).toContain("New session");
  expect(container.querySelector(".session-title-in")).toBeNull();

  const preference = SETTINGS.sessionList("universe");
  await act(async () => { await settings.set(preference, { ...settings.get(preference), showSessionIds: true }); });
  expect(row().textContent).toContain("kept");
});

it("reveals only changed names and skips the transition with reduced motion", async () => {
  await show("/u/universe/sessions/kept");
  const header = container.querySelector("header h1")!;
  const update = async (displayName: string | null) => {
    await act(async () => {
      client.setQueryData(["session", "universe", "kept"], { ...session, displayName });
      await vi.advanceTimersByTimeAsync(10);
    });
  };
  await update("Release review");
  expect(header.querySelector('[aria-hidden="true"]')?.textContent).toBe("Kept session");
  const incoming = header.querySelector(".session-title-in")!;
  expect(incoming.textContent).toBe("Release review");
  await act(async () => { incoming.dispatchEvent(new Event("animationend", { bubbles: true })); });
  expect(header.textContent).toBe("Release review");
  await update("Release review");
  expect(header.querySelector(".session-title-in")).toBeNull();

  await settings.set(SETTINGS.reducedMotion, "on");
  await update(null);
  expect(header.textContent).toBe("New session");
  expect(header.querySelector(".session-title-in")).toBeNull();
});

it("reopens the last session, closed and filtered out, keeping the list's filters", async () => {
  await settings.set(lastSession, "kept");
  await show("/u/universe/sessions?metadata=team%3Dweb");
  expect(location).toBe("/u/universe/sessions/kept?metadata=team%3Dweb");
  expect(container.textContent).toContain("Kept session");
});

it("shows the list on a phone", async () => {
  vi.stubGlobal("innerWidth", 500);
  await settings.set(lastSession, "kept");
  await show("/u/universe/sessions");
  expect(location).toBe("/u/universe/sessions");
});

it("forgets a session that is not found and goes back to the list", async () => {
  await settings.set(lastSession, "deleted");
  await show("/u/universe/sessions?metadata=team%3Dweb");
  expect(location).toBe("/u/universe/sessions?metadata=team%3Dweb");
  expect(settings.get(lastSession)).toBeNull();
  expect(container.querySelector('[aria-label="New session composer"]')).not.toBeNull();
});

it("keeps showing a session that fails to load for another reason", async () => {
  await show("/u/universe/sessions/unreachable");
  expect(location).toBe("/u/universe/sessions/unreachable");
  expect(settings.get(lastSession)).toBe("unreachable");
});

const newKey = newSessionDraftKey("universe", "user");
const message = () => container.querySelector<HTMLTextAreaElement>('textarea[aria-label="Message"]')!;
const openNew = () => act(async () => container.querySelector<HTMLButtonElement>('[aria-label="New session"]')!.click());

it("picks a greeting once and keeps it while opening the draft", async () => {
  const random = vi.spyOn(Math, "random").mockReturnValue(0.999);
  try {
    const greeting = () => container.querySelector('[aria-label="New session composer"] h2')?.textContent;
    await show("/u/universe/sessions");
    expect(greeting()).toBe("Where to, Captain?");
    random.mockReturnValue(0.01);
    await openNew();
    expect(greeting()).toBe("Where to, Captain?");
  } finally {
    random.mockRestore();
  }
});

it("starts the starscape when the phone opens the draft and fades it without disturbing the input", async () => {
  vi.stubGlobal("innerWidth", 390);
  void settings.set(SETTINGS.composerDraft(newKey), "Check the plan");
  await show("/u/universe/sessions");
  const sky = () => container.querySelector('[aria-label="New session composer"] [data-starscape]');
  const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
  expect(sky()).toBeNull();
  await advance(STARSCAPE_HOLD_MS + STARSCAPE_FADE_OUT_MS);
  await openNew();
  expect(sky()?.classList.contains("opacity-0")).toBe(false);
  await advance(STARSCAPE_HOLD_MS);
  expect(sky()?.classList.contains("opacity-0")).toBe(true);
  await advance(STARSCAPE_FADE_OUT_MS);
  expect(sky()).toBeNull();
  expect(document.activeElement).toBe(message());
  expect(message().value).toBe("Check the plan");
});

it("respects the starscape and reduced motion preferences in a new session", async () => {
  await settings.set(SETTINGS.starscape, false);
  await show("/u/universe/sessions?new=session");
  expect(container.querySelector("[data-starscape]")).toBeNull();
  await act(async () => {
    await settings.set(SETTINGS.reducedMotion, "on");
    await settings.set(SETTINGS.starscape, true);
  });
  expect(container.querySelector("[data-starscape]")).toBeNull();
  await act(async () => settings.reset(SETTINGS.reducedMotion));
});

async function settle() {
  for (let i = 0; i < 4; i++) await act(async () => { await vi.advanceTimersByTimeAsync(10); });
}
async function send() {
  await act(async () => { message().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })); });
  await settle();
}

it("opens a draft over the remembered session and keeps filters out of the creation intent", async () => {
  await show("/u/universe/sessions/kept?metadata=team%3Dweb");
  await openNew();
  await settle();
  expect(location).toBe("/u/universe/sessions?metadata=team%3Dweb&new=session");
  expect(message()).toBe(document.activeElement);
  expect(settings.get(lastSession)).toBe("kept");
  expect(mocks.api.mock.calls.some(([method]) => method === "POST")).toBe(false);
});

it("keeps the first message in its created session after a send error, retrying the same run", async () => {
  const fallback = mocks.api.getMockImplementation()!;
  let deliveries = 0;
  const created = { ...session, id: "created", lifecycleStatus: "open", displayName: undefined };
  mocks.api.mockImplementation(async (method, path, ...args) => {
    if (method === "POST" && path.endsWith("/sessions")) return created;
    if (path.endsWith("/sessions/created")) return created;
    if (path.endsWith("/created/messages")) {
      if (++deliveries === 1) throw new Error("Connection interrupted");
      return { run: { id: "first", status: "running" } };
    }
    return fallback(method, path, ...args);
  });
  const input = "Read the attached image";
  void settings.set(SETTINGS.composerDraft(newKey), input);
  await settings.set(SETTINGS.composerAttachments(newKey), [{
    id: "image", name: "logo.png", size: 120, kind: "image", mime: "image/png", blobRef: "sha256:" + "a".repeat(64),
  }]);
  await settings.set(lastSession, "kept");
  await show("/u/universe/sessions?new=session&metadata=team%3Dweb");
  await send();
  expect(location).toBe("/u/universe/sessions/created?metadata=team%3Dweb");
  expect(container.textContent).toContain("Connection interrupted");
  expect(message().value).toBe(input);
  expect(container.textContent).toContain("logo.png");
  expect(settings.get(SETTINGS.composerDraft(newKey))).toBe("");
  expect(settings.get(SETTINGS.composerAttachments(newKey))).toEqual([]);
  await send();
  const posts = mocks.api.mock.calls.filter(([method]) => method === "POST");
  expect(posts).toHaveLength(3);
  expect(posts[1]).toEqual(posts[2]);
  expect(posts[2]![2].submissionId).toBe(posts[0]![2].submissionId);
  expect(settings.get(SETTINGS.firstSend(sessionDraftKey("universe", "created")))).toBeNull();
  expect(message().value).toBe("");
});

it("does not reopen a session when its first send finishes after navigation", async () => {
  let finish!: (session: { id: string }) => void;
  const pending = new Promise<{ id: string }>((resolve) => { finish = resolve; });
  const fallback = mocks.api.getMockImplementation()!;
  mocks.api.mockImplementation(async (method, path, ...args) => {
    if (method === "POST" && path.endsWith("/sessions")) return pending;
    if (path.endsWith("/created/messages")) return { run: { id: "first", status: "running" } };
    return fallback(method, path, ...args);
  });
  void settings.set(SETTINGS.composerDraft(newKey), "Hello");
  await show("/u/universe/sessions?new=session");
  await send();
  await send();
  expect(mocks.api.mock.calls.filter(([method]) => method === "POST")).toHaveLength(1);
  await act(async () => { root.render(null); });
  await show("/u/universe/sessions?new=session");
  await act(async () => finish({ id: "created" }));
  await settle();
  expect(location).toBe("/u/universe/sessions?new=session");
  expect(message().value).toBe("");
  expect(mocks.api.mock.calls.filter(([method]) => method === "POST")).toHaveLength(2);
});
