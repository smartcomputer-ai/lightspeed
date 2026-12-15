import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { schema } from "@lightspeed-ai/platform-db";
import { HTTP_CONTRACT_REVISION } from "@lightspeed-ai/sdk/server";
import { organizationFixture } from "../test/organization-fixture.js";
import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";
import { deleteEnvironmentProvider, runProviderPass } from "./environment-provider-attachments.js";

let fixture: Awaited<ReturnType<typeof organizationFixture>>;
let bindings: Map<string, string[]>;
let writes: string[][];
let failWrite: boolean;
let failInventory: boolean;
const mine = "22222222-2222-4222-8222-222222222222";
const rule = "/environment-providers/alpha/rules";
const choices = "/universes/work/environment-providers";
const offered = { scope: "deployment", mode: "offered" };
const required = { scope: "organization", organization: "a", mode: "required" };
const put = (rules: unknown[], dryRun = false) => fixture.request(rule, "PUT", { rules, dryRun });
const choose = (providerIds: string[], dryRun = false) => fixture.request(choices, "PUT", { providerIds, dryRun });

beforeEach(async () => {
  fixture = await organizationFixture();
  await fixture.asUser("owner", true);
  bindings = new Map();
  writes = [];
  failWrite = false;
  failInventory = false;
  vi.stubGlobal("fetch", async (input: string | Request | URL, init?: RequestInit) => {
    const { operation, params } = decodeHttpRequest(input, init);
    const unavailable = () => problemResponse({ status: 500, kind: "internal", detail: "private runtime details" });
    switch (operation) {
      case "initialize": return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
      case "deployment/environment-providers/list": return Response.json({ providers: [{ providerId: "alpha", displayName: "Alpha" }] });
      case "deployment/environment-providers/delete": return Response.json({ provider: { providerId: params.providerId } });
      case "deployment/environment-provider-bindings/list":
        return Response.json({ bindings: (bindings.get(params.universe) ?? []).map(providerId => ({ providerId })) });
      case "deployment/environment-providers/bindings/replace":
        writes.push(params.providerIds);
        if (failWrite) return unavailable();
        bindings.set(params.universe, params.providerIds);
        return Response.json({ bindings: params.providerIds.map((providerId: string) => ({ providerId })) });
      case "environments/list":
        if (failInventory || params.providerId !== "alpha") return unavailable();
        return Response.json(params.after ? { environments: [{ environmentId: "two" }] } : { environments: [{ environmentId: "one" }], nextAfter: "one" });
      default: throw new Error(operation);
    }
  });
}, 30000);
afterEach(async () => { vi.unstubAllGlobals(); await fixture.postgres.close(); });

it("limits distribution to unrestricted admins and choices to owners of reached universes", async () => {
  await fixture.asUser("owner");
  expect((await put([offered])).status).toBe(403);
  expect((await fixture.request(rule)).status).toBe(403);
  expect((await fixture.request("/environment-provider-rules")).status).toBe(403);
  const admin = await fixture.asUser("owner", true);
  fixture.setSubject({ ...admin, credential: { kind: "personalKey", id: "key", restrictions: { organizationIds: ["organization-a"] } } });
  expect((await put([offered])).status).toBe(403);
  await fixture.asUser("owner", true);
  expect((await put([required, { ...required, organization: "organization-a" }])).status).toBe(400);
  expect((await put([{ ...required, organization: "absent" }])).status).toBe(400);
  expect((await put([offered])).status).toBe(200);
  expect(await (await fixture.request(rule)).json()).toMatchObject({ providerId: "alpha", rules: [offered] });
  await fixture.asUser("viewer");
  expect((await choose(["alpha"])).status).toBe(403);
  expect(await (await fixture.request(choices)).json()).toMatchObject({ providers: [{ ...offered, chosen: false, attached: false, displayName: "Alpha" }] });
  await fixture.asUser("owner");
  expect((await choose(["other"])).status).toBe(400);
  expect((await choose(["alpha", "alpha"])).status).toBe(400);
  expect(await (await choose(["alpha"], true)).json()).toMatchObject({ changes: [{ before: [], after: ["alpha"] }] });
  expect(await fixture.db.select().from(schema.universeProviderChoices)).toEqual([]);
  expect(await (await choose(["alpha"])).json()).toMatchObject({ providers: [{ chosen: true, attached: true }], sync: { status: "synced" } });
  expect(bindings.get(fixture.universe.lightspeedUniverseId)).toEqual(["alpha"]);
});

it("resolves personal and organization rules, drops stale choices and previews paginated impact without writes", async () => {
  await fixture.db.insert(schema.organization).values({ id: "personal-other", name: "Other", slug: "personal-other", personalUserId: "other", createdAt: new Date() });
  await fixture.db.insert(schema.universes).values({ organizationId: "personal-other", name: "Mine", handle: "mine", lightspeedUniverseId: mine });
  const personal = { scope: "personalOrganizations", mode: "required" };
  expect((await put([offered, personal])).status).toBe(200);
  expect(bindings.get(mine)).toEqual(["alpha"]);
  expect((await choose(["alpha"])).status).toBe(200);
  expect((await put([offered, required, personal])).status).toBe(200);
  expect((await choose(["alpha"])).status).toBe(400);
  expect(await fixture.db.select().from(schema.universeProviderChoices)).toEqual([]);
  const count = writes.length;
  expect(await (await put([offered, personal], true)).json()).toMatchObject({ changes: [{ handle: "work", before: ["alpha"], after: [], affectedEnvironments: 2 }] });
  expect(writes).toHaveLength(count);
  expect(await (await fixture.request(choices)).json()).toMatchObject({ providers: [{ mode: "required", attached: true }] });
  failInventory = true;
  expect(await (await put([offered, personal], true)).json()).toMatchObject({ changes: [{ affectedEnvironments: null }] });
  expect((await put([offered, personal])).status).toBe(200);
  expect(bindings.get(fixture.universe.lightspeedUniverseId)).toEqual([]);
  expect((await choose(["alpha"])).status).toBe(200);
  await expect(deleteEnvironmentProvider(fixture.context, "alpha")).rejects.toMatchObject({ status: 409 });
  expect((await put([])).status).toBe(200);
  expect(await fixture.db.select().from(schema.universeProviderChoices)).toEqual([]);
  await expect(deleteEnvironmentProvider(fixture.context, "alpha")).resolves.toMatchObject({ provider: { providerId: "alpha" } });
});

it("retains a failed owner revocation and retries only the current set of providers", async () => {
  const id = fixture.universe.lightspeedUniverseId;
  await fixture.db.insert(schema.environmentProviderRules).values({ providerId: "other", scope: "deployment", mode: "required" });
  expect((await put([offered])).status).toBe(200);
  expect((await choose(["alpha"])).status).toBe(200);
  expect(bindings.get(id)).toEqual(["alpha", "other"]);
  expect(await (await choose([], true)).json()).toMatchObject({ changes: [{ after: ["other"], affectedEnvironments: 2 }] });
  failWrite = true;
  expect(await (await choose([])).json()).toMatchObject({ sync: { status: "failed" } });
  expect(await fixture.db.select().from(schema.universeProviderChoices)).toEqual([]);
  expect(bindings.get(id)).toEqual(["alpha", "other"]);
  failWrite = false;
  await runProviderPass(fixture.context, false);
  expect(bindings.get(id)).toEqual(["other"]);
  const count = writes.length;
  expect((await put([offered])).status).toBe(200);
  expect(writes).toHaveLength(count);
});

it("recovers pending and failed work, never retries a superseded grant, and repairs runtime drift", async () => {
  const id = fixture.universe.lightspeedUniverseId;
  expect(await (await fixture.request("/environment-provider-rules")).json()).toMatchObject({ universes: [{ universeId: id, sync: { status: "pending" } }] });
  bindings.set(id, ["stray"]);
  await runProviderPass(fixture.context, false);
  expect(bindings.get(id)).toEqual([]);
  failWrite = true;
  expect((await put([required])).status).toBe(200);
  expect(await fixture.db.select().from(schema.universeProviderSync)).toMatchObject([{ status: "failed", error: expect.stringContaining("retry") }]);
  expect(await (await fixture.request(choices)).text()).not.toContain("private runtime details");
  expect((await put([])).status).toBe(200);
  failWrite = false;
  await runProviderPass(fixture.context, false);
  expect(writes.at(-1)).toEqual([]);
  expect((await put([required])).status).toBe(200);
  bindings.set(id, ["stray"]);
  await runProviderPass(fixture.context);
  expect(bindings.get(id)).toEqual(["alpha"]);
  const count = writes.length;
  await runProviderPass(fixture.context);
  expect(writes).toHaveLength(count);
  expect(await (await fixture.request("/environment-provider-rules")).json()).toMatchObject({ universes: [{ providerIds: ["alpha"], sync: { status: "synced", error: null } }] });
});
