// @vitest-environment jsdom
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { PermissionIdentityProvider } from "@/lib/permissions";
import { resourceTimestamp } from "@/lib/resource-status";
import { TranscriptEntryView } from "./transcript-view";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/universes", async (original) => ({
  ...await original<typeof import("@/lib/universes")>(),
  useActiveUniverse: () => ({ universe: { id: "universe-1", handle: "work" }, handle: "work", isLoading: false }),
}));

let root: Root;
let container: HTMLDivElement;
const sentAtMs = Date.now() - 5 * 60_000;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  mocks.api.mockReset().mockResolvedValue({ people: [{ id: "user-priya", name: "Priya Example", kind: "user" }] });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

async function render(node: ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await act(async () => root.render(
    <QueryClientProvider client={client}>
      <PermissionIdentityProvider userId="user-ada" platformAdmin={false}>{node}</PermissionIdentityProvider>
    </QueryClientProvider>,
  ));
  // Lookups are batched on the next tick.
  await act(async () => { await new Promise((resolve) => setTimeout(resolve, 5)); });
}

const userMessage = (author: string | null, origin?: string) => ({
  kind: "message" as const, key: "entry-1", role: "user" as const, text: "Is CI slow?", sentAtMs,
  ...(origin ? { origin } : {}),
  ...(author ? { author: { kind: "actor" as const, id: author, source: "requestedBy" as const } } : {}),
});
const bubble = () => container.querySelector('[data-slot="bubble"]');

it("heads another member's message with their name and when they sent it", async () => {
  await render(<TranscriptEntryView entry={userMessage("user-priya")} />);
  // The name arrives with the lookup, which a busy machine can delay.
  await act(async () => {
    await vi.waitFor(() => expect(container.textContent).toBe("Priya Example5m agoIs CI slow?"));
  });
  expect(mocks.api).toHaveBeenCalledWith("GET", "/api/ui/universes/universe-1/people?ids=user-priya");
  expect(container.querySelector("time")?.getAttribute("datetime")).toBe(new Date(sentAtMs).toISOString());
  expect(bubble()?.getAttribute("title")).toBe(resourceTimestamp(sentAtMs));
});

it("shows no header on the viewer's own message, only the full time on hover", async () => {
  await render(<TranscriptEntryView entry={userMessage("user-ada")} />);
  expect(container.textContent).toBe("Is CI slow?");
  expect(bubble()?.getAttribute("title")).toBe(resourceTimestamp(sentAtMs));
  expect(mocks.api).not.toHaveBeenCalled();
});

it("calls a member the server does not name another member", async () => {
  mocks.api.mockResolvedValue({ people: [] });
  await render(<TranscriptEntryView entry={userMessage("user-gone")} />);
  expect(container.textContent).toBe("Another member5m agoIs CI slow?");
});

it("leaves messages without a known author unheaded", async () => {
  await render(<TranscriptEntryView entry={userMessage(null)} />);
  expect(container.textContent).toBe("Is CI slow?");
  expect(mocks.api).not.toHaveBeenCalled();
});
