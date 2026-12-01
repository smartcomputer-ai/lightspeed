// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { SETTINGS, settings } from "@/lib/settings";
import { BotsPage } from "./BotsPage";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", () => ({
  useActiveUniverse: () => ({ universe: { id: "universe", role: "viewer", actions: ["read"] }, handle: "universe", isLoading: false }),
  useFeature: () => true,
}));
vi.mock("@/components/bot/detail", () => ({
  BotDetail: ({ bot }: { bot: { botId: string } }) => <div>Open bot {bot.botId}</div>,
}));

let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
let location = "";
const bot = { botId: "bot", displayName: "Test bot", profileId: "shared", revision: 1, eventSeq: 0, enabled: true, createdAtMs: 0, updatedAtMs: 0, triggerCount: 0, pendingCount: 0, lastEvent: null };
const lastBot = SETTINGS.lastBot("universe");

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  window.localStorage.clear();
  mocks.api.mockReset().mockImplementation(async (_method: string, path: string) => {
    if (path.endsWith("/bots")) return { bots: [bot] };
    if (path.endsWith("/bots/bot")) return { bot };
    if (path.endsWith("/state")) return { state: { controller: { mainSessionId: "main", sessions: [], activeDeliveries: [] } } };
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
          <Route path="/u/:handle/bots" element={<BotsPage />} />
          <Route path="/u/:handle/bots/:botId" element={<BotsPage />} />
        </Routes>
      </MemoryRouter>
    </PermissionIdentityProvider></QueryClientProvider>,
  ));
  for (let i = 0; i < 3; i++) await act(async () => { await vi.advanceTimersByTimeAsync(10); });
}

it("remembers the bot that is open", async () => {
  await show("/u/universe/bots/bot");
  expect(settings.get(lastBot)).toBe("bot");
});

it("reopens the last bot on its main conversation on a wide screen", async () => {
  await settings.set(lastBot, "bot");
  await show("/u/universe/bots");
  expect(location).toBe("/u/universe/bots/bot");
  expect(container.textContent).toContain("Open bot bot");
});

it("shows the roster on a phone", async () => {
  vi.stubGlobal("innerWidth", 500);
  await settings.set(lastBot, "bot");
  await show("/u/universe/bots");
  expect(location).toBe("/u/universe/bots");
  expect(settings.get(lastBot)).toBe("bot");
});

it("forgets a bot the roster no longer lists", async () => {
  await settings.set(lastBot, "deleted");
  await show("/u/universe/bots");
  expect(location).toBe("/u/universe/bots");
  expect(container.textContent).toContain("Pick a bot");
  expect(settings.get(lastBot)).toBeNull();
});
