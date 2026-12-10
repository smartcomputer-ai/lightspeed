import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { schema } from "@lightspeed-ai/platform-db";
import { seedDevelopment } from "./development-seed.js";
import { identityEnv, identityFixture } from "../test/identity-fixture.js";
import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";

vi.mock("better-auth/crypto", async importOriginal => ({ ...await importOriginal<typeof import("better-auth/crypto")>(), hashPassword: vi.fn(async () => "hashed-password") }));
let fixture: Awaited<ReturnType<typeof identityFixture>>;
let handle = "test";
let requests: Array<ReturnType<typeof decodeHttpRequest>>;
let runtimeUniverses: Map<string, string[]>;
/// The launcher's shared vault, when it seeded one, and the providers it holds.
let developmentVault: string | undefined;
let developmentProviders: string[];
const developmentVaultId = "6c696768-7473-4065-8064-0000000000a1";
beforeEach(async () => {
  fixture = await identityFixture({ ...identityEnv, oidc: null, personalOrganizations: false, devSeed: true, lightspeedApiUrl: "https://runtime.example/api/v1", lightspeedApiToken: "seed-runtime-token-12345678901234567890" });
  handle = "test"; requests = []; runtimeUniverses = new Map(); developmentVault = undefined; developmentProviders = ["model:openai"];
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const request = decodeHttpRequest(url, init); requests.push(request);
    if (request.operation === "deployment/vaults/read") {
      return request.params.vault === "development" && developmentVault
        ? Response.json({ vault: { vaultId: developmentVault, handle: "development", universes: 0, createdAtMs: 1, updatedAtMs: 1 } })
        : problemResponse({ status: 404, kind: "notFound", detail: "vault not found" });
    }
    if (request.operation === "providers/list") {
      expect(request.params.vault).toBe(developmentVault);
      return Response.json({ providers: developmentProviders.map(providerId => ({ providerId })) });
    }
    expect(request.operation).toBe("deployment/universes/create");
    const created = !runtimeUniverses.has(request.params.universeId);
    if (created) runtimeUniverses.set(request.params.universeId, request.params.vaults ?? []);
    return Response.json({ created, universe: { universeId: request.params.universeId, handle } });
  }));
}, 30000);
afterEach(async () => { vi.unstubAllGlobals(); await fixture?.postgres.close(); });
it("does nothing unless development seeding is explicitly enabled", async () => {
  await seedDevelopment(fixture.db, { ...fixture.env, devSeed: false });
  expect(fetch).not.toHaveBeenCalled();
  expect(await fixture.db.select().from(schema.organization)).toEqual([]);
});
it("creates one shared development organization, Creator memberships and separate universe grants", async () => {
  await seedDevelopment(fixture.db, fixture.env);
  expect(await fixture.db.select().from(schema.organization)).toMatchObject([{ slug: "development", personalUserId: null, defaultProtected: false }]);
  const memberships = await fixture.db.select().from(schema.member);
  expect(memberships.map(member => member.role).sort()).toEqual(["admin", "creator", "creator", "creator"]);
  expect((await fixture.db.select().from(schema.universeGrants)).map(grant => grant.role).sort()).toEqual(["contributor", "operator", "owner", "viewer"]);
  expect(await fixture.db.select().from(schema.universes)).toMatchObject([{ handle: "test", features: { bots: true } }]);
});
it("reruns without duplicating organizations, universe grants or credential logins", async () => {
  await seedDevelopment(fixture.db, fixture.env); await seedDevelopment(fixture.db, fixture.env);
  expect(await fixture.db.select().from(schema.organization)).toHaveLength(1);
  expect(await fixture.db.select().from(schema.universes)).toHaveLength(1);
  expect(await fixture.db.select().from(schema.universeGrants)).toHaveLength(4);
  expect(await fixture.db.select().from(schema.account)).toHaveLength(4);
});
it("preserves runtime renames without changing the organization slug", async () => {
  await seedDevelopment(fixture.db, fixture.env); handle = "renamed-test";
  await seedDevelopment(fixture.db, fixture.env);
  expect((await fixture.db.select().from(schema.universes))[0]?.handle).toBe("renamed-test");
  expect((await fixture.db.select().from(schema.organization))[0]?.slug).toBe("development");
});
it("creates the Test universe without shared vaults, which the startup repair attaches", async () => {
  await seedDevelopment(fixture.db, fixture.env);
  expect(requests.map(request => request.operation)).toEqual(["deployment/universes/create", "deployment/vaults/read"]);
  expect(requests[0]?.params).not.toHaveProperty("vaults");
  expect(await fixture.db.select().from(schema.vaultRules)).toEqual([]);
});
it("requires the launcher's development vault for every universe, once", async () => {
  developmentVault = developmentVaultId;
  await seedDevelopment(fixture.db, fixture.env);
  await seedDevelopment(fixture.db, fixture.env);
  expect(await fixture.db.select().from(schema.vaultRules)).toMatchObject([{ vaultId: developmentVaultId, scope: "deployment", organizationId: null, mode: "required", position: 0 }]);
});
it("leaves an empty development vault without a rule", async () => {
  developmentVault = developmentVaultId; developmentProviders = [];
  await seedDevelopment(fixture.db, fixture.env);
  expect(await fixture.db.select().from(schema.vaultRules)).toEqual([]);
});
it("keeps the rules an admin set for the development vault", async () => {
  developmentVault = developmentVaultId;
  await fixture.db.insert(schema.organization).values({ id: "research", name: "Research", slug: "research", createdAt: new Date() });
  await fixture.db.insert(schema.vaultRules).values({ vaultId: developmentVaultId, scope: "organization", organizationId: "research", mode: "offered" });
  await seedDevelopment(fixture.db, fixture.env);
  expect(await fixture.db.select().from(schema.vaultRules)).toMatchObject([{ scope: "organization", organizationId: "research", mode: "offered" }]);
});
it("declares a required template with the development default models of the configured provider, once", async () => {
  developmentVault = developmentVaultId;
  await seedDevelopment(fixture.db, fixture.env);
  await seedDevelopment(fixture.db, fixture.env);
  const templates = await fixture.db.select().from(schema.templates);
  expect(templates).toMatchObject([{ handle: "development-models", updatedBy: "development-seed", content: { modelDefaults: { agentRun: { providerId: "openai", apiKind: "openai:responses" }, speechToText: { providerId: "openai", model: "gpt-transcribe" } } } }]);
  expect(await fixture.db.select().from(schema.templateRules)).toMatchObject([{ templateId: templates[0]!.id, scope: "deployment", mode: "required", takeOver: false }]);
  // The provider changes with the keys in .env, and the template follows.
  developmentProviders = ["model:anthropic"];
  await seedDevelopment(fixture.db, fixture.env);
  const [anthropic] = await fixture.db.select().from(schema.templates);
  expect(anthropic!.content).toEqual({ modelDefaults: { agentRun: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-sonnet-5-5" } } });
  expect(anthropic!.contentHash).not.toBe(templates[0]!.contentHash);
});
it("declares no model template without a provider key, and keeps one an admin changed", async () => {
  await seedDevelopment(fixture.db, fixture.env);
  expect(await fixture.db.select().from(schema.templates)).toEqual([]);
  developmentVault = developmentVaultId;
  await fixture.db.insert(schema.templates).values({ handle: "development-models", content: {}, contentHash: "edited", updatedBy: "admin" });
  await seedDevelopment(fixture.db, fixture.env);
  expect(await fixture.db.select().from(schema.templates)).toMatchObject([{ contentHash: "edited", updatedBy: "admin" }]);
  expect(await fixture.db.select().from(schema.templateRules)).toEqual([]);
});
