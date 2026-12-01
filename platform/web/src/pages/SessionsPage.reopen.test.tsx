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
  window.localStorage.clear();
  mocks.api.mockReset().mockImplementation(async (_method: string, path: string) => {
    // The list leaves the closed session out.
    if (path.includes("/sessions?")) return { sessions: [] };
    if (path.endsWith("/sessions/kept")) return session;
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
  expect(container.textContent).toContain("Pick a session");
});

it("keeps showing a session that fails to load for another reason", async () => {
  await show("/u/universe/sessions/unreachable");
  expect(location).toBe("/u/universe/sessions/unreachable");
  expect(settings.get(lastSession)).toBe("unreachable");
});
