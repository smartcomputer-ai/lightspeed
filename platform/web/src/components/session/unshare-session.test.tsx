// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { UnshareSessionDialog, useCanUnshareSession } from "./sharing";
import { settleQueries } from "@/test/settle-queries";

const mocks = vi.hoisted(() => ({ api: vi.fn(), role: "contributor" as string, openChange: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));
vi.mock("@/lib/permissions", () => ({
  usePermissionIdentity: () => "alice",
  useActionPermissions: () => ({ can: (action: string) => (universeActions([mocks.role as UniverseRole]) as Set<string>).has(action) }),
}));
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.api.mockReset().mockResolvedValue({ access: { visibility: "restricted" } });
  mocks.openChange.mockReset();
  mocks.role = "contributor";
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear(); container.remove(); vi.useRealTimers(); vi.unstubAllGlobals();
});

function Probe({ creator, visibility, delegated = false }: { creator: string; visibility: "universe" | "restricted"; delegated?: boolean }) {
  const can = useCanUnshareSession("u", { visibility, createdBy: { kind: "actor", id: creator } }, delegated);
  return <p>{can ? "yes" : "no"}</p>;
}
async function canUnshare(role: string, props: Parameters<typeof Probe>[0]) {
  mocks.role = role;
  await act(async () => root.render(<Probe {...props} />));
  return container.textContent === "yes";
}

it("offers making a shared session private to its creator and to Owners", async () => {
  expect(await canUnshare("contributor", { creator: "alice", visibility: "universe" })).toBe(true);
  expect(await canUnshare("contributor", { creator: "bob", visibility: "universe" })).toBe(false);
  expect(await canUnshare("operator", { creator: "bob", visibility: "universe" })).toBe(false);
  expect(await canUnshare("viewer", { creator: "alice", visibility: "universe" })).toBe(false);
  expect(await canUnshare("owner", { creator: "bob", visibility: "universe" })).toBe(true);
});

it("does not offer it for private work or a sub-agent's session", async () => {
  expect(await canUnshare("owner", { creator: "alice", visibility: "restricted" })).toBe(false);
  expect(await canUnshare("owner", { creator: "alice", visibility: "universe", delegated: true })).toBe(false);
});

it("makes the session private once confirmed", async () => {
  await act(async () => root.render(<QueryClientProvider client={client}>
    <UnshareSessionDialog universeId="u" sessionId="s" open onOpenChange={mocks.openChange} />
  </QueryClientProvider>));
  expect(document.body.textContent).toContain("Everyone else loses access, including people who wrote in it.");
  await act(async () => [...document.body.querySelectorAll("button")].find((node) => node.textContent === "Make private")!.click());
  await settleQueries(client, { minSteps: 4 });
  expect(mocks.api.mock.calls).toEqual([["POST", "/api/ui/universes/u/sessions/s/unshare"]]);
  expect(mocks.openChange).toHaveBeenCalledWith(false);
});
