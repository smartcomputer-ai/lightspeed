import { and, eq, isNull } from "drizzle-orm";
import { hashPassword } from "better-auth/crypto";
import { schema, type Db } from "@lightspeed-ai/platform-db";
import type { UniverseRole } from "@lightspeed-ai/platform-shared";
import type { ServerEnv } from "./env.js";
import { LightspeedApiError } from "@lightspeed-ai/sdk";
import { deploymentClient } from "./runtime-client.js";
import { contentHash } from "./template-plan.js";

const testUniverseId = "6c696768-7473-4065-8064-000000000010";
export const developmentOrganizationId = "6c696768-7473-4065-8064-000000000014";
const testUsers = [
  { role: "operator", name: "Operator", id: "6c696768-7473-4065-8064-000000000011" },
  { role: "contributor", name: "Contributor", id: "6c696768-7473-4065-8064-000000000012" },
  { role: "viewer", name: "Viewer", id: "6c696768-7473-4065-8064-000000000013" },
] as const;

/** One shared development organization; developers can create independent universes. */
export async function seedDevelopment(db: Db, env: ServerEnv): Promise<void> {
  if (!env.devSeed) return;
  if (!env.adminEmail || !env.adminPassword) throw new Error("development seeding requires a bootstrap admin email and password");
  const [admin] = await db.select().from(schema.user).where(eq(schema.user.email, env.adminEmail)).limit(1);
  if (!admin) throw new Error("development seeding requires an existing bootstrap admin login");
  const [organization] = await db.select().from(schema.organization).where(eq(schema.organization.id, developmentOrganizationId)).limit(1);
  if (!organization) await db.insert(schema.organization).values({ id: developmentOrganizationId, name: "Development", slug: "development", defaultProtected: false, requireProtected: false, createdAt: new Date() });
  const client = deploymentClient(env);
  const created = await client.call("deployment/universes/create", { universeId: testUniverseId, handle: "test" });
  const [prior] = await db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, testUniverseId)).limit(1);
  if (prior && prior.organizationId !== developmentOrganizationId) throw new Error("development Test universe must belong to the development organization");
  const universe = prior ?? (await db.insert(schema.universes).values({ organizationId: developmentOrganizationId, name: "Test", handle: created.universe.handle, lightspeedUniverseId: testUniverseId, createdBy: admin.id, features: { bots: true }, runtimeConfiguration: { protected: false } }).returning())[0]!;
  await db.update(schema.universes).set({ handle: created.universe.handle }).where(eq(schema.universes.id, universe.id));
  await ensureMember(db, admin.id, "admin"); await ensureGrant(db, universe.id, admin.id, "owner");
  for (const fixture of testUsers) {
    const email = `${fixture.role}@lightspeed.dev`;
    const [existing] = await db.select().from(schema.user).where(eq(schema.user.email, email)).limit(1);
    const userId = existing?.id ?? fixture.id;
    if (!existing) {
      const password = await hashPassword(env.adminPassword);
      await db.transaction(async tx => {
        await tx.insert(schema.user).values({ id: fixture.id, name: fixture.name, email, emailVerified: true });
        await tx.insert(schema.account).values({ id: crypto.randomUUID(), accountId: fixture.id, providerId: "credential", userId: fixture.id, password });
      });
    }
    await ensureMember(db, userId, "creator"); await ensureGrant(db, universe.id, userId, fixture.role);
  }
  await declareDevelopmentModels(db, await requireDevelopmentVault(db, env));
  console.log("[development] Shared development organization and Test universe ready");
}

/** The launcher's `development` vault, once it holds a provider key, is
 * required for every universe; the startup repair then attaches it. An empty
 * vault, left when the keys leave `.env`, gets no rule, so it does not take a
 * place in every universe. A rule an admin set for the vault since is kept. */
/// Returns the providers the vault holds, by id.
async function requireDevelopmentVault(db: Db, env: ServerEnv): Promise<string[]> {
  const client = deploymentClient(env);
  let vaultId: string;
  try { vaultId = (await client.call("deployment/vaults/read", { vault: "development" })).vault.vaultId; }
  catch (error) {
    if (error instanceof LightspeedApiError && error.kind === "notFound") return [];
    throw error;
  }
  const { providers = [] } = await client.call("providers/list", { vault: vaultId });
  const [rule] = await db.select({ id: schema.vaultRules.id }).from(schema.vaultRules).where(eq(schema.vaultRules.vaultId, vaultId)).limit(1);
  if (!rule && providers.length > 0) await db.insert(schema.vaultRules).values({ vaultId, scope: "deployment", mode: "required" });
  return providers.map(provider => provider.providerId);
}

/// The development deployment's default models, chosen by which provider key
/// the launcher stored: OpenAI first, then Anthropic. Model ids are the
/// built-in catalog's.
const DEVELOPMENT_MODEL_DEFAULTS = {
  openai: {
    agentRun: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6.2-sol" },
    speechToText: { providerId: "openai", apiKind: "openai:audio-transcriptions", model: "gpt-transcribe" },
  },
  anthropic: {
    agentRun: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-sonnet-5-5" },
  },
} as const;
export const DEVELOPMENT_MODELS_TEMPLATE = "development-models";
const SEED_AUTHOR = "development-seed";

/// A template, required for every universe, that gives each the development
/// default models for the configured provider. It is installed, not copied:
/// the deployment's default models are managed, follow the provider keys and
/// cannot be changed in a universe; a slot the provider no longer serves is
/// cleared. A Platform Admin who wants defaults that universes tailor makes
/// the rule a starter. The seed keeps the template in step with the provider
/// keys while it is the seed's own; one a Platform Admin has changed since is
/// left alone. Without a known provider there is none.
async function declareDevelopmentModels(db: Db, providers: readonly string[]) {
  const provider = (["openai", "anthropic"] as const).find(id => providers.some(providerId => providerId === id || providerId === `model:${id}`));
  if (!provider) return;
  const content = { modelDefaults: DEVELOPMENT_MODEL_DEFAULTS[provider] };
  const document = { displayName: "Development models", description: "The development deployment's default models, from the provider key in .env.", tags: ["development"], content, contentHash: contentHash(content), updatedBy: SEED_AUTHOR };
  const [current] = await db.select().from(schema.templates).where(and(eq(schema.templates.handle, DEVELOPMENT_MODELS_TEMPLATE), isNull(schema.templates.deletedAt))).limit(1);
  if (current && current.updatedBy !== SEED_AUTHOR) return;
  if (current) {
    if (current.contentHash !== document.contentHash) await db.update(schema.templates).set({ ...document, updatedAt: new Date() }).where(eq(schema.templates.id, current.id));
    return;
  }
  await db.transaction(async tx => {
    const [template] = await tx.insert(schema.templates).values({ handle: DEVELOPMENT_MODELS_TEMPLATE, ...document }).returning();
    await tx.insert(schema.templateRules).values({ templateId: template!.id, scope: "deployment", mode: "required" });
  });
}
async function ensureMember(db: Db, userId: string, role: "admin" | "creator") {
  const [current] = await db.select().from(schema.member).where(and(eq(schema.member.organizationId, developmentOrganizationId), eq(schema.member.userId, userId))).limit(1);
  if (current) await db.update(schema.member).set({ role }).where(eq(schema.member.id, current.id));
  else await db.insert(schema.member).values({ id: crypto.randomUUID(), organizationId: developmentOrganizationId, userId, role, createdAt: new Date() });
}
async function ensureGrant(db: Db, universeId: string, userId: string, role: UniverseRole) {
  const [current] = await db.select().from(schema.universeGrants).where(and(eq(schema.universeGrants.universeId, universeId), eq(schema.universeGrants.userId, userId))).limit(1);
  if (current) await db.update(schema.universeGrants).set({ role }).where(eq(schema.universeGrants.id, current.id));
  else await db.insert(schema.universeGrants).values({ universeId, userId, role });
}
