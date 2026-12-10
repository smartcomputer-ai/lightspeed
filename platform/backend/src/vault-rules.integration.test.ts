import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Hono } from "hono";
import { eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { HTTP_CONTRACT_REVISION } from "@lightspeed-ai/sdk/server";
import { organizationFixture } from "../test/organization-fixture.js";
import { userSubject } from "../test/subject-fixture.js";
import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";
import type { AuthContext } from "./auth-context.js";
import type { ApiVariables } from "./context.js";
import { vaultAdminRoutes } from "./routes/vaults.js";
import { changeWithVaultLists, convertTemplateVaultsToChoices, managedUniverse, reconcileAllUniverseVaults, reconcileUniverseVaultLists } from "./vault-attachments.js";

let fixture: Awaited<ReturnType<typeof organizationFixture>>;
/// The fake runtime: shared vaults by id, each universe's shared vaults, and
/// the vaults something in a universe still uses (`<universe>:<vault>`).
let vaults: Map<string, { handle: string; displayName: string | null }>;
let lists: Map<string, string[]>;
let inUse: Set<string>;
/// When set, the runtime fails a vault delete this way instead of answering.
let deleteFailure: Error | undefined;
let requests: Array<ReturnType<typeof decodeHttpRequest>>;

const ids = { team: "aaaaaaaa-0000-4000-8000-000000000001", research: "aaaaaaaa-0000-4000-8000-000000000002", starter: "aaaaaaaa-0000-4000-8000-000000000003", fallback: "aaaaaaaa-0000-4000-8000-000000000004" };
const universes = { work: "11111111-1111-4111-8111-111111111111", lab: "11111111-1111-4111-8111-111111111112", b: "11111111-1111-4111-8111-111111111113", mine: "11111111-1111-4111-8111-111111111114", outside: "11111111-1111-4111-8111-111111111115" };

function vaultView(vaultId: string) {
  const vault = vaults.get(vaultId)!;
  return { vaultId, handle: vault.handle, displayName: vault.displayName, universes: [...lists.values()].filter(list => list.includes(vaultId)).length, createdAtMs: 1, updatedAtMs: 1 };
}
function resolve(reference: string) {
  return vaults.has(reference) ? reference : [...vaults].find(([, vault]) => vault.handle === reference)?.[0];
}

beforeEach(async () => {
  fixture = await organizationFixture();
  requests = []; inUse = new Set(); deleteFailure = undefined;
  vaults = new Map([[ids.team, { handle: "team", displayName: "Team" }], [ids.research, { handle: "research-keys", displayName: null }], [ids.starter, { handle: "starter", displayName: "Starter" }], [ids.fallback, { handle: "fallback", displayName: null }]]);
  lists = new Map(Object.values(universes).map(universe => [universe, []]));
  // Organization A has Work and Lab; B has one; a personal organization has Mine.
  // Outside exists only at the runtime.
  await fixture.db.insert(schema.organization).values({ id: "personal-other", name: "Other", slug: "personal-other", personalUserId: "other", createdAt: new Date() });
  await fixture.db.insert(schema.universes).values([
    { organizationId: "organization-a", name: "Lab", handle: "lab", lightspeedUniverseId: universes.lab },
    { organizationId: "organization-b", name: "B", handle: "b-universe", lightspeedUniverseId: universes.b },
    { organizationId: "personal-other", name: "Mine", handle: "mine", lightspeedUniverseId: universes.mine },
  ]);
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const request = decodeHttpRequest(url, init); requests.push(request);
    const params = request.params as Record<string, any>;
    switch (request.operation) {
      case "initialize": return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
      case "deployment/vaults/list": return Response.json({ vaults: [...vaults.keys()].map(vaultView) });
      case "deployment/vaults/read": {
        const vaultId = resolve(params.vault);
        return vaultId ? Response.json({ vault: vaultView(vaultId) }) : problemResponse({ status: 404, kind: "notFound", detail: "vault not found" });
      }
      case "deployment/vaults/delete": {
        const vaultId = resolve(params.vault);
        if (!vaultId) return Response.json({ vaultId: params.vault, deleted: false });
        if (deleteFailure) throw deleteFailure;
        const attached = [...lists.values()].filter(list => list.includes(vaultId)).length;
        if (attached) return problemResponse({ status: 409, kind: "conflict", detail: `credential vault ${vaultId} is attached to ${attached} universe(s); detach it before deleting it` });
        vaults.delete(vaultId);
        return Response.json({ vaultId, deleted: true });
      }
      case "vaults/list":
        if (!lists.has(request.universe!)) return problemResponse({ status: 404, kind: "notFound", detail: "universe not found" });
        return Response.json({ vaults: [{ vaultId: request.universe, own: true, position: 0 }, ...lists.get(request.universe!)!.map((vaultId, index) => ({ vaultId, own: false, position: index + 1, handle: vaults.get(vaultId)?.handle }))] });
      case "deployment/universes/vaults/put": {
        const universe = params.universe as string;
        const removed = lists.get(universe)!.find(vaultId => !params.vaults.includes(vaultId) && inUse.has(`${universe}:${vaultId}`));
        if (removed) return problemResponse({ status: 409, kind: "conflict", detail: `credential vault ${removed} is still used by MCP server tracker; change those first` });
        lists.set(universe, params.vaults);
        return Response.json({ vaults: [] });
      }
      case "credentials/revoke":
        return Response.json({ credential: { credentialId: params.credentialId, vault: params.vault, exposure: "brokered", status: "revoked" } });
      default: throw new Error(`unexpected runtime call ${request.operation}`);
    }
  }));
}, 30000);
afterEach(async () => { vi.unstubAllGlobals(); await fixture?.postgres.close(); });

const puts = () => requests.filter(request => request.operation === "deployment/universes/vaults/put");
const putRules = (vault: string, rules: unknown[], extra: Record<string, unknown> = {}) => fixture.request(`/vaults/${vault}/rules`, "PUT", { rules, ...extra });
const putChoices = (universe: string, chosen: string[], extra: Record<string, unknown> = {}) => fixture.request(`/universes/${universe}/vaults`, "PUT", { vaults: chosen, ...extra });
async function json<T = any>(response: Response): Promise<T> { return await response.json() as T; }
function restricted(platformAdmin: boolean, restrictions: AuthContext["credential"]["restrictions"]): AuthContext {
  const subject = userSubject("owner", platformAdmin);
  return { ...subject, credential: { kind: "personalKey", id: "key", restrictions } } as AuthContext;
}

it("lets only an unrestricted Platform Admin read and set where a vault applies", async () => {
  for (const [method, path, body] of [["GET", "/vault-rules"], ["GET", "/vaults/team/rules"], ["PUT", "/vaults/team/rules", { rules: [] }]] as const) {
    await fixture.asUser("owner");
    expect((await fixture.request(path, method, body)).status, `${method} ${path}`).toBe(403);
    fixture.setSubject(restricted(true, { organizationIds: ["organization-a"] }));
    expect((await fixture.request(path, method, body)).status, `${method} ${path} restricted`).toBe(403);
  }
  fixture.setSubject(restricted(true, { readOnly: true }));
  expect((await putRules("team", [])).status).toBe(403);
  expect(puts()).toEqual([]);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "vault.rules.put"))).toEqual([]);
});

it("replaces a vault's rules, naming organizations by handle, and attaches it to every universe they require it for", async () => {
  await fixture.asUser("owner", true);
  const response = await putRules("team", [{ scope: "organization", organization: "a", mode: "required" }, { scope: "personalOrganizations", mode: "offered", position: 3 }]);
  expect(response.status).toBe(200);
  const body = await json(response);
  expect(body.vaultId).toBe(ids.team);
  expect(body.rules).toEqual([
    { vaultId: ids.team, scope: "personalOrganizations", organizationId: null, organizationHandle: null, mode: "offered", position: 3 },
    { vaultId: ids.team, scope: "organization", organizationId: "organization-a", organizationHandle: "a", mode: "required", position: 0 },
  ]);
  expect(body.changes.map((change: { handle: string }) => change.handle).sort()).toEqual(["lab", "work"]);
  expect(body.changes.find((change: { handle: string }) => change.handle === "work")).toMatchObject({ universeId: fixture.universe.id, organizationId: "organization-a", before: [], after: [ids.team] });
  expect(lists.get(universes.work)).toEqual([ids.team]);
  expect(lists.get(universes.lab)).toEqual([ids.team]);
  expect(lists.get(universes.b)).toEqual([]);
  expect(lists.get(universes.mine)).toEqual([]);
  expect(await json(await fixture.request("/vaults/team/rules"))).toEqual({ vaultId: ids.team, rules: body.rules });
  expect((await json(await fixture.request("/vault-rules"))).rules).toEqual(body.rules);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "vault.rules.put"))).toMatchObject([{ actorId: "owner", targetId: ids.team, details: { rules: "2" } }]);

  // Applying the same rules again writes nothing.
  requests = [];
  expect((await json(await putRules(ids.team, [{ scope: "organization", organization: "organization-a", mode: "required" }, { scope: "personalOrganizations", mode: "offered", position: 3 }]))).changes).toEqual([]);
  expect(puts()).toEqual([]);
});

it("refuses an unknown organization or vault, a scope named twice, and an organization on another scope", async () => {
  await fixture.asUser("owner", true);
  const unknown = await putRules("team", [{ scope: "organization", organization: "nowhere", mode: "required" }]);
  expect(unknown.status).toBe(400);
  expect((await json(unknown)).detail).toBe("unknown organization nowhere");
  expect((await putRules("team", [{ scope: "deployment", mode: "required" }, { scope: "deployment", mode: "offered" }])).status).toBe(400);
  expect((await putRules("team", [{ scope: "organization", organization: "a", mode: "required" }, { scope: "organization", organization: "organization-a", mode: "offered" }])).status).toBe(400);
  expect((await putRules("team", [{ scope: "deployment", organization: "a", mode: "required" }])).status).toBe(400);
  expect((await putRules("team", [{ scope: "organization", mode: "required" }])).status).toBe(400);
  expect((await putRules("missing", [])).status).toBe(404);
  expect((await fixture.request("/vaults/missing/rules")).status).toBe(404);
  expect(await fixture.db.select().from(schema.vaultRules)).toEqual([]);
  expect(puts()).toEqual([]);
});

it("reports what a dry run would change without writing anything", async () => {
  await fixture.asUser("owner", true);
  const response = await putRules("team", [{ scope: "deployment", mode: "required" }], { dryRun: true });
  expect(response.status).toBe(200);
  expect((await json(response)).changes.map((change: { handle: string }) => change.handle).sort()).toEqual(["b-universe", "lab", "mine", "work"]);
  expect(await fixture.db.select().from(schema.vaultRules)).toEqual([]);
  expect(puts()).toEqual([]);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "vault.rules.put"))).toEqual([]);
});

it("leaves a universe missing at the runtime to its repair and changes the others", async () => {
  await fixture.asUser("owner", true);
  lists.delete(universes.lab);
  const error = vi.spyOn(console, "error").mockImplementation(() => {});
  const response = await putRules("team", [{ scope: "deployment", mode: "required" }]);
  expect(response.status).toBe(200);
  expect((await json(response)).changes.map((change: { handle: string }) => change.handle).sort()).toEqual(["b-universe", "mine", "work"]);
  expect(puts().map(request => request.params.universe)).not.toContain(universes.lab);
  expect(error).toHaveBeenCalledWith(expect.stringContaining("lab is missing at the runtime"));
  error.mockRestore();
});

it("refuses a rule that would give a universe more than seven shared vaults, naming it", async () => {
  await fixture.asUser("owner", true);
  for (let index = 0; index < 7; index++) {
    const vaultId = `cccccccc-0000-4000-8000-00000000000${index}`;
    vaults.set(vaultId, { handle: `extra-${index}`, displayName: null });
    await fixture.db.insert(schema.vaultRules).values({ vaultId, scope: "personalOrganizations", mode: "required" });
  }
  const response = await putRules("team", [{ scope: "deployment", mode: "required" }]);
  expect(response.status).toBe(409);
  expect((await json(response)).detail).toBe("This would give mine more than 7 shared vaults; a universe uses at most 7.");
  expect(puts()).toEqual([]);
  expect(await fixture.db.select().from(schema.vaultRules).where(eq(schema.vaultRules.vaultId, ids.team))).toEqual([]);
});

it("refuses to detach a vault a universe still uses, naming it, and puts back the lists it changed", async () => {
  await fixture.asUser("owner", true);
  expect((await putRules("team", [{ scope: "organization", organization: "a", mode: "required" }])).status).toBe(200);
  inUse.add(`${universes.lab}:${ids.team}`);
  const response = await putRules("team", []);
  expect(response.status).toBe(409);
  const detail = (await json(response)).detail as string;
  expect(detail).toContain("The shared vaults of lab cannot change");
  expect(detail).toContain("MCP server tracker");
  expect(lists.get(universes.work)).toEqual([ids.team]);
  expect(lists.get(universes.lab)).toEqual([ids.team]);
  expect(await fixture.db.select().from(schema.vaultRules)).toHaveLength(1);
});

it("lets a universe's Owner choose offered vaults in order, but not required or unoffered ones", async () => {
  await fixture.asUser("owner", true);
  await putRules("team", [{ scope: "deployment", mode: "required" }]);
  await putRules("research-keys", [{ scope: "organization", organization: "a", mode: "offered" }]);
  await putRules("starter", [{ scope: "deployment", mode: "offered" }]);
  await putRules("fallback", [{ scope: "organization", organization: "b", mode: "offered" }]);
  await fixture.asUser("owner");

  const chosen = await putChoices("work", ["starter", ids.research]);
  expect(chosen.status).toBe(200);
  const body = await json(chosen);
  expect(lists.get(universes.work)).toEqual([ids.starter, ids.research, ids.team]);
  expect(body.changes).toEqual([{ universeId: fixture.universe.id, handle: "work", organizationId: "organization-a", before: [ids.team], after: [ids.starter, ids.research, ids.team] }]);
  expect(body.vaults).toEqual([
    { vaultId: ids.starter, handle: "starter", displayName: "Starter", mode: "offered", scope: "deployment", chosen: true, attached: true, position: 1, templates: [] },
    { vaultId: ids.research, handle: "research-keys", displayName: null, mode: "offered", scope: "organization", chosen: true, attached: true, position: 2, templates: [] },
    { vaultId: ids.team, handle: "team", displayName: "Team", mode: "required", scope: "deployment", chosen: false, attached: true, position: 3, templates: [] },
  ]);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "universe.vaults.choices.put"))).toMatchObject([{ actorId: "owner", universeId: fixture.universe.id }]);

  const required = await putChoices("work", ["team"]);
  expect(required.status).toBe(400);
  expect((await json(required)).detail).toBe("team is required for work and always attached.");
  const unoffered = await putChoices("work", ["fallback"]);
  expect((await json(unoffered)).detail).toBe("fallback is not offered to work.");
  expect((await json(await putChoices("work", ["nothing"]))).detail).toBe("nothing is not offered to work.");
  expect((await putChoices("work", ["starter", ids.starter])).status).toBe(400);

  // A member who is not its Owner sees the result but changes nothing.
  await fixture.asUser("viewer");
  expect((await putChoices("work", [])).status).toBe(403);
  const read = await fixture.request("/universes/work/vaults");
  expect(read.status).toBe(200);
  expect((await json(read)).vaults).toEqual(body.vaults);
  expect(lists.get(universes.work)).toEqual([ids.starter, ids.research, ids.team]);
});

it("lists offered vaults not chosen after the attached ones, and changes nothing in a dry run", async () => {
  await fixture.asUser("owner", true);
  await putRules("starter", [{ scope: "deployment", mode: "offered" }]);
  await putRules("research-keys", [{ scope: "organization", organization: "a", mode: "offered" }]);
  await fixture.asUser("owner");
  expect((await json(await fixture.request("/universes/work/vaults"))).vaults.map((entry: { handle: string; attached: boolean }) => [entry.handle, entry.attached])).toEqual([["research-keys", false], ["starter", false]]);
  requests = [];
  const dryRun = await json(await putChoices("work", ["starter"], { dryRun: true }));
  expect(dryRun.changes).toEqual([expect.objectContaining({ handle: "work", before: [], after: [ids.starter] })]);
  expect(puts()).toEqual([]);
  expect(await fixture.db.select().from(schema.universeVaultChoices)).toEqual([]);
});

it("forgets a choice when its vault is no longer offered, and detaches it", async () => {
  await fixture.asUser("owner", true);
  await putRules("starter", [{ scope: "deployment", mode: "offered" }]);
  await fixture.asUser("owner");
  await putChoices("work", ["starter"]);
  // Required keeps the choice: offering it again restores the universe's pick.
  await fixture.asUser("owner", true);
  await putRules("starter", [{ scope: "deployment", mode: "required" }]);
  expect(await fixture.db.select().from(schema.universeVaultChoices)).toHaveLength(1);
  const response = await json(await putRules("starter", []));
  expect(response.changes.map((change: { handle: string }) => change.handle).sort()).toEqual(["b-universe", "lab", "mine", "work"]);
  expect(await fixture.db.select().from(schema.universeVaultChoices)).toEqual([]);
  expect(lists.get(universes.work)).toEqual([]);
});

it("keeps a choice of a vault made required when the universe's other choices change", async () => {
  await fixture.asUser("owner", true);
  await putRules("starter", [{ scope: "deployment", mode: "offered" }]);
  await putRules("research-keys", [{ scope: "organization", organization: "a", mode: "offered" }]);
  await fixture.asUser("owner");
  await putChoices("work", ["starter"]);
  await fixture.asUser("owner", true);
  await putRules("starter", [{ scope: "deployment", mode: "required" }]);
  await fixture.asUser("owner");
  expect((await putChoices("work", ["research-keys"])).status).toBe(200);
  expect(lists.get(universes.work)).toEqual([ids.research, ids.starter]);
  // Offered again, it is still chosen, after the choice made since.
  await fixture.asUser("owner", true);
  await putRules("starter", [{ scope: "deployment", mode: "offered" }]);
  expect(lists.get(universes.work)).toEqual([ids.research, ids.starter]);
  const entries = (await json(await fixture.request("/universes/work/vaults"))).vaults as Array<{ handle: string }>;
  expect(entries.find(entry => entry.handle === "starter")).toMatchObject({ mode: "offered", chosen: true, position: 2 });
});

it("deletes a vault with its rules and choices after detaching it from every universe", async () => {
  await fixture.asUser("owner", true);
  await putRules("team", [{ scope: "organization", organization: "a", mode: "required" }]);
  await putRules("starter", [{ scope: "deployment", mode: "offered" }]);
  await putChoices("work", ["starter"]);
  const response = await fixture.request("/api/v1/vaults/starter", "DELETE");
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ vaultId: ids.starter, deleted: true });
  expect(vaults.has(ids.starter)).toBe(false);
  expect(lists.get(universes.work)).toEqual([ids.team]);
  expect(await fixture.db.select().from(schema.vaultRules).where(eq(schema.vaultRules.vaultId, ids.starter))).toEqual([]);
  expect(await fixture.db.select().from(schema.universeVaultChoices)).toEqual([]);
  expect(await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "vault.delete"))).toMatchObject([{ targetId: ids.starter }]);
  // Members never reach shared vault administration.
  await fixture.asUser("owner");
  expect((await fixture.request("/api/v1/vaults/team", "DELETE")).status).toBe(403);
  expect(vaults.has(ids.team)).toBe(true);
});

it("keeps a vault, its rules and the lists when a universe still uses it or one the Platform does not manage has it", async () => {
  await fixture.asUser("owner", true);
  await putRules("team", [{ scope: "organization", organization: "a", mode: "required" }]);
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => { c.set("session", { user: { id: "owner", role: "admin" } } as ApiVariables["session"]); c.set("auth", userSubject("owner", true)); await next(); });
  app.route("/api/ui/admin", vaultAdminRoutes(fixture.context));

  inUse.add(`${universes.lab}:${ids.team}`);
  const used = await app.request("/api/ui/admin/vaults/team", { method: "DELETE" });
  expect(used.status).toBe(409);
  expect((await used.json() as { error: string }).error).toContain("The shared vaults of lab cannot change");
  expect(lists.get(universes.work)).toEqual([ids.team]);

  inUse.clear();
  lists.set(universes.outside, [ids.team]);
  const outside = await app.request("/api/ui/admin/vaults/team", { method: "DELETE" });
  expect(outside.status).toBe(409);
  expect((await outside.json() as { error: string }).error).toContain("is attached to 1 universe(s)");
  expect(lists.get(universes.work)).toEqual([ids.team]);
  expect(lists.get(universes.lab)).toEqual([ids.team]);
  expect(vaults.has(ids.team)).toBe(true);
  expect(await fixture.db.select().from(schema.vaultRules)).toHaveLength(1);
});

it("detaches a vault from a managed universe that has it without a rule before deleting it", async () => {
  await fixture.asUser("owner", true);
  await putRules("team", [{ scope: "organization", organization: "a", mode: "required" }]);
  lists.set(universes.b, [ids.starter, ids.team]);
  const response = await fixture.request("/api/v1/vaults/team", "DELETE");
  expect(response.status).toBe(200);
  expect(lists.get(universes.b)).toEqual([ids.starter]);
  expect(lists.get(universes.work)).toEqual([]);
  expect(vaults.has(ids.team)).toBe(false);
});

it("puts the lists back when the runtime fails to delete the vault", async () => {
  await fixture.asUser("owner", true);
  await putRules("team", [{ scope: "organization", organization: "a", mode: "required" }]);
  deleteFailure = new Error("interrupted");
  const response = await fixture.request("/api/v1/vaults/team", "DELETE");
  expect(response.status).toBeGreaterThanOrEqual(500);
  expect(lists.get(universes.work)).toEqual([ids.team]);
  expect(lists.get(universes.lab)).toEqual([ids.team]);
  expect(vaults.has(ids.team)).toBe(true);
  expect(await fixture.db.select().from(schema.vaultRules)).toHaveLength(1);
});

it("repairs at startup only the lists that differ, and goes on past a universe that refuses", async () => {
  await fixture.db.insert(schema.vaultRules).values([{ vaultId: ids.team, scope: "deployment", mode: "required" }, { vaultId: ids.research, scope: "personalOrganizations", mode: "required" }]);
  lists.set(universes.work, [ids.team]);
  lists.set(universes.lab, [ids.starter]);
  inUse.add(`${universes.lab}:${ids.starter}`);
  lists.set(universes.outside, [ids.fallback]);
  const error = vi.spyOn(console, "error").mockImplementation(() => {});
  expect(await reconcileAllUniverseVaults(fixture.context)).toEqual({ changed: 2, refused: 1 });
  expect(puts().map(request => request.params.universe).sort()).toEqual([universes.lab, universes.b, universes.mine].sort());
  expect(lists.get(universes.b)).toEqual([ids.team]);
  expect(lists.get(universes.mine)).toEqual([ids.research, ids.team]);
  expect(lists.get(universes.lab)).toEqual([ids.starter]);
  expect(lists.get(universes.outside)).toEqual([ids.fallback]);
  expect(error).toHaveBeenCalledWith(expect.stringContaining("lab"), expect.stringContaining("MCP server tracker"));
  error.mockRestore();

  requests = [];
  expect(await reconcileAllUniverseVaults({ ...fixture.context, env: { ...fixture.context.env, lightspeedApiUrl: null } })).toEqual({ changed: 0, refused: 0 });
  expect(requests).toEqual([]);
});

/// A template installed in Work (or `universe`) that lists `vaultReferences`.
async function installTemplate(vaultReferences: string[], status: "applied" | "copied" | "removing" = "applied", universe = fixture.universe.id) {
  const [template] = await fixture.db.insert(schema.templates).values({ handle: "analytics", displayName: "Analytics", content: { vaults: vaultReferences }, contentHash: "hash" }).returning();
  await fixture.db.insert(schema.universeTemplates).values({ universeId: universe, templateId: template!.id, status });
  return template!;
}

it("attaches the vaults of installed templates where the rules offer them, and denies the rest", async () => {
  await fixture.asUser("owner", true);
  await putRules("team", [{ scope: "organization", organization: "a", mode: "required" }]);
  await putRules("fallback", [{ scope: "organization", organization: "b", mode: "offered" }]);
  const template = await installTemplate(["starter", "fallback", "missing"]);

  // A rule change counts the template's vaults.
  const offered = await json(await putRules("starter", [{ scope: "deployment", mode: "offered" }]));
  expect(offered.changes).toEqual([expect.objectContaining({ handle: "work", before: [ids.team], after: [ids.starter, ids.team] })]);
  expect(lists.get(universes.work)).toEqual([ids.starter, ids.team]);
  expect(lists.get(universes.lab)).toEqual([ids.team]);

  await fixture.asUser("owner");
  const entries = (await json(await fixture.request("/universes/work/vaults"))).vaults;
  expect(entries[0]).toEqual({ vaultId: ids.starter, handle: "starter", displayName: "Starter", mode: "offered", scope: "deployment", chosen: false, attached: true, position: 1, templates: [{ templateId: template.id, handle: "analytics", displayName: "Analytics" }] });
  expect(entries[1]).toMatchObject({ vaultId: ids.team, templates: [] });

  // Nothing to write; the result names what the template does not get.
  requests = [];
  const result = await reconcileUniverseVaultLists(fixture.context, [fixture.universe.id, "99999999-0000-4000-8000-000000000000"]);
  expect([...result.keys()]).toEqual([fixture.universe.id]);
  expect(result.get(fixture.universe.id)).toMatchObject({
    list: [ids.starter, ids.team], before: [ids.starter, ids.team],
    denied: [{ templateId: template.id, vault: "fallback", reason: "notOffered" }, { templateId: template.id, vault: "missing", reason: "unknown" }],
  });
  expect(puts()).toEqual([]);

  // A starter copy installs nothing, and an ended link detaches its vaults.
  await fixture.db.update(schema.universeTemplates).set({ status: "copied" }).where(eq(schema.universeTemplates.templateId, template.id));
  const detached = await reconcileUniverseVaultLists(fixture.context, [fixture.universe.id]);
  expect(detached.get(fixture.universe.id)).toMatchObject({ list: [ids.team], before: [ids.starter, ids.team], denied: [] });
  expect(lists.get(universes.work)).toEqual([ids.team]);
});

it("keeps a template's vaults while its removal is under way, and refuses to detach one still in use", async () => {
  await fixture.asUser("owner", true);
  await putRules("starter", [{ scope: "deployment", mode: "offered" }]);
  const template = await installTemplate(["starter"], "removing");
  await reconcileUniverseVaultLists(fixture.context, [fixture.universe.id]);
  expect(lists.get(universes.work)).toEqual([ids.starter]);

  inUse.add(`${universes.work}:${ids.starter}`);
  await fixture.db.delete(schema.universeTemplates).where(eq(schema.universeTemplates.templateId, template.id));
  await expect(reconcileUniverseVaultLists(fixture.context, [fixture.universe.id])).rejects.toMatchObject({ status: 409 });
  expect(lists.get(universes.work)).toEqual([ids.starter]);
});

it("turns a template's offered vaults into the universe's own choices, after the ones it has", async () => {
  await fixture.asUser("owner", true);
  await putRules("team", [{ scope: "deployment", mode: "required" }]);
  await putRules("starter", [{ scope: "deployment", mode: "offered" }]);
  await putRules("research-keys", [{ scope: "organization", organization: "a", mode: "offered" }]);
  await putRules("fallback", [{ scope: "organization", organization: "b", mode: "offered" }]);
  await putChoices("work", ["research-keys"]);
  const template = await installTemplate(["team", "starter", "research-keys", "fallback", "missing"]);
  const work = managedUniverse(fixture.universe, null);

  await fixture.db.transaction(tx => convertTemplateVaultsToChoices(fixture.context, tx, work, template.id));
  const choices = await fixture.db.select().from(schema.universeVaultChoices).where(eq(schema.universeVaultChoices.universeId, fixture.universe.id));
  expect(choices.sort((a, b) => a.position - b.position).map(({ vaultId, position }) => [vaultId, position])).toEqual([[ids.research, 0], [ids.starter, 1]]);

  // Unlinked, the vaults stay: they are the universe's own now.
  await fixture.db.delete(schema.universeTemplates).where(eq(schema.universeTemplates.templateId, template.id));
  await reconcileUniverseVaultLists(fixture.context, [fixture.universe.id]);
  expect(lists.get(universes.work)).toEqual([ids.research, ids.starter, ids.team]);

  // Converting again adds nothing.
  await fixture.db.transaction(tx => convertTemplateVaultsToChoices(fixture.context, tx, work, template.id));
  expect(await fixture.db.select().from(schema.universeVaultChoices).where(eq(schema.universeVaultChoices.universeId, fixture.universe.id))).toHaveLength(2);
});

it("turns only the vaults an ended link had attached into choices, so no other template's vault is pushed out", async () => {
  const extra = Array.from({ length: 4 }, (_, index) => `aaaaaaaa-0000-4000-8000-00000000001${index}`);
  extra.forEach((vaultId, index) => vaults.set(vaultId, { handle: `extra-${index}`, displayName: null }));
  await fixture.asUser("owner", true);
  await putRules("team", [{ scope: "deployment", mode: "required" }]);
  for (const vault of ["starter", "research-keys", "fallback", ...extra]) await putRules(vault, [{ scope: "deployment", mode: "offered" }]);
  await putChoices("work", ["research-keys", "fallback", "extra-0", "extra-1"]);
  // Four chosen and one required vault leave room for two: analytics gets both, billing's is denied.
  const analytics = await installTemplate(["starter", "extra-2"]);
  const [billing] = await fixture.db.insert(schema.templates).values({ handle: "billing", content: { vaults: ["extra-3"] }, contentHash: "hash" }).returning();
  await fixture.db.insert(schema.universeTemplates).values({ universeId: fixture.universe.id, templateId: billing!.id, status: "applied" });
  const result = await reconcileUniverseVaultLists(fixture.context, [fixture.universe.id]);
  const attached = [ids.research, ids.fallback, extra[0], extra[1], ids.starter, extra[2], ids.team];
  expect(result.get(fixture.universe.id)).toMatchObject({ list: attached, denied: [{ templateId: billing!.id, vault: "extra-3", reason: "limit" }] });
  inUse.add(`${universes.work}:${extra[2]}`);
  const work = managedUniverse(fixture.universe, null);
  const choices = async () => (await fixture.db.select().from(schema.universeVaultChoices).where(eq(schema.universeVaultChoices.universeId, fixture.universe.id))).map(choice => choice.vaultId).sort();

  // Billing unlinked: its vault was never attached, so it does not become a choice.
  await fixture.db.delete(schema.universeTemplates).where(eq(schema.universeTemplates.templateId, billing!.id));
  expect(await fixture.db.transaction(tx => convertTemplateVaultsToChoices(fixture.context, tx, work, billing!.id))).toEqual([]);
  expect(await choices()).toEqual([ids.research, ids.fallback, extra[0], extra[1]].sort());
  await reconcileUniverseVaultLists(fixture.context, [fixture.universe.id]);
  expect(lists.get(universes.work)).toEqual(attached);

  // Analytics unlinked with content it never applied: the vaults it has move, not the new ones.
  await fixture.db.update(schema.templates).set({ content: { vaults: ["extra-3"] } }).where(eq(schema.templates.id, analytics.id));
  await fixture.db.delete(schema.universeTemplates).where(eq(schema.universeTemplates.templateId, analytics.id));
  expect(await fixture.db.transaction(tx => convertTemplateVaultsToChoices(fixture.context, tx, work, analytics.id))).toEqual([]);
  expect(await fixture.db.transaction(tx => convertTemplateVaultsToChoices(fixture.context, tx, work, analytics.id, { references: ["starter", "extra-2"] }))).toEqual([ids.starter, extra[2]]);
  await reconcileUniverseVaultLists(fixture.context, [fixture.universe.id]);
  expect(lists.get(universes.work)).toEqual(attached);
});

it("ends a link together with detaching its vaults, and keeps the link when the runtime refuses", async () => {
  await fixture.asUser("owner", true);
  await putRules("starter", [{ scope: "deployment", mode: "offered" }]);
  const template = await installTemplate(["starter"], "removing");
  await reconcileUniverseVaultLists(fixture.context, [fixture.universe.id]);
  expect(lists.get(universes.work)).toEqual([ids.starter]);
  const link = () => fixture.db.select().from(schema.universeTemplates).where(eq(schema.universeTemplates.templateId, template.id));
  const end = () => changeWithVaultLists(fixture.context, [fixture.universe.id], async tx => {
    const gone = await tx.delete(schema.universeTemplates).where(eq(schema.universeTemplates.templateId, template.id)).returning();
    return { value: gone.length, reconcile: gone.length > 0 };
  }, tx => tx.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.id, fixture.universe.id)).for("key share"));

  inUse.add(`${universes.work}:${ids.starter}`);
  await expect(end()).rejects.toMatchObject({ status: 409 });
  expect(await link()).toHaveLength(1);
  expect(lists.get(universes.work)).toEqual([ids.starter]);

  inUse.clear();
  const ended = await end();
  expect(ended.value).toBe(1);
  expect(ended.results.get(fixture.universe.id)).toMatchObject({ list: [], before: [ids.starter] });
  expect(await link()).toEqual([]);
  expect(lists.get(universes.work)).toEqual([]);

  // A change that asks for no reconcile commits alone.
  requests = [];
  expect(await changeWithVaultLists(fixture.context, [fixture.universe.id], async () => ({ value: "none", reconcile: false }))).toEqual({ value: "none", results: new Map() });
  expect(requests).toEqual([]);
});

it("changes credentials of shared vaults only, never a universe's own vault through the admin routes", async () => {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => { c.set("session", { user: { id: "owner", role: "admin" } } as ApiVariables["session"]); c.set("auth", userSubject("owner", true)); await next(); });
  app.route("/api/ui/admin", vaultAdminRoutes(fixture.context));
  const send = (path: string, method: string, body?: unknown) => app.request(`/api/ui/admin/vaults/${path}`, { method, headers: { "content-type": "application/json" }, ...(body === undefined ? {} : { body: JSON.stringify(body) }) });

  for (const [path, method, body] of [
    [`${universes.work}/credentials`, "POST", { credentialId: "tracker", secret: "value", exposure: "retrievable" }],
    [`${universes.work}/credentials/tracker/replace`, "POST", { secret: "value" }],
    [`${universes.work}/credentials/tracker`, "DELETE"],
  ] as const) {
    expect((await send(path, method, body)).status, `${method} ${path}`).toBe(404);
  }
  expect(requests.map(request => request.operation).filter(operation => operation.startsWith("credentials/"))).toEqual([]);

  const revoked = await send("team/credentials/tracker", "DELETE");
  expect(revoked.status).toBe(200);
  expect(requests.find(request => request.operation === "credentials/revoke")?.params).toMatchObject({ vault: ids.team, credentialId: "tracker" });
});
