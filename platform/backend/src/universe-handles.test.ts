import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { organizationFixture } from "../test/organization-fixture.js";
import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";
import { isUniverseHandleViolation } from "./universe-handles.js";

let fixture: Awaited<ReturnType<typeof organizationFixture>>;
let inventory: Map<string, Record<string, unknown>>;
const newId = "33333333-3333-4333-8333-333333333333";
const unclaimedId = "44444444-4444-4444-8444-444444444444";
beforeEach(async () => {
  fixture = await organizationFixture();
  inventory = new Map([
    [fixture.universe.lightspeedUniverseId, runtimeView(fixture.universe.lightspeedUniverseId, "work")],
    // In the runtime but in no organization, so absent from Platform's cache.
    [unclaimedId, runtimeView(unclaimedId, "research")],
  ]);
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const request = decodeHttpRequest(url, init);
    if (request.operation === "initialize") return Response.json({ runtime: "runtime", contractRevision: "1", caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
    const id = String(request.params.universeId ?? request.params.universe);
    if (request.operation === "deployment/universes/create") {
      if ([...inventory.values()].some(universe => universe.handle === request.params.handle && universe.universeId !== id)) {
        return problemResponse({ type: "about:blank", title: "Conflict", detail: "universe handle is already in use", status: 409, kind: "conflict" });
      }
      const universe = inventory.get(id) ?? runtimeView(id, String(request.params.handle));
      inventory.set(id, universe); return Response.json({ created: true, universe });
    }
    const current = inventory.get(id);
    if (!current) return problemResponse({ type: "about:blank", title: "Not found", detail: "universe not found", status: 404, kind: "notFound" });
    return Response.json({ universe: current });
  }));
}, 30000);
afterEach(async () => { vi.unstubAllGlobals(); await fixture?.postgres.close(); });
function runtimeView(id: string, handle: string) { return { universeId: id, handle, metadata: {}, protected: false, expiresAtMs: null, createdAtMs: 1, sessions: 0, profiles: 0, workspaces: 0, blobBytes: 0 }; }

it("names the taken handle when another universe in the Platform holds it", async () => {
  await fixture.asUser("creator");
  const response = await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Work" });
  expect(response.status).toBe(409);
  expect(await response.json()).toMatchObject({ kind: "conflict", detail: expect.stringContaining('The handle "work" is already used') });
  expect(inventory.has(newId)).toBe(false);
});

it("releases the reservation when the runtime refuses a taken handle, so a retry can choose another", async () => {
  await fixture.asUser("creator");
  const refused = await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Research" });
  expect(refused.status).toBe(409);
  expect(await refused.json()).toMatchObject({ kind: "conflict", detail: expect.stringContaining('The handle "research" is already used') });
  expect(await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, newId))).toHaveLength(0);

  // The same creation id, with a corrected handle; the quota leaves room for one.
  const retried = await fixture.request("/organizations/organization-a/universes", "POST", { universeId: newId, name: "Research", handle: "research-2" });
  expect(retried.status).toBe(200);
  expect(await retried.json()).toMatchObject({ universe: { handle: "research-2", lightspeedUniverseId: newId } });
});

it("recognizes the handle constraint that a concurrent creation reaches after the check", async () => {
  const error = await fixture.db.insert(schema.universes).values({ organizationId: "organization-a", lightspeedUniverseId: newId, name: "Copy", handle: "work" })
    .then(() => undefined, (caught: unknown) => caught);
  expect(isUniverseHandleViolation(error)).toBe(true);
});
