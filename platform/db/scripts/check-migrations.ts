import assert from "node:assert/strict";
import { cp, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { migrate } from "drizzle-orm/node-postgres/migrator";
import pg from "pg";
import { createDb, migrateDb } from "../src/index.js";

const baseUrl = process.env.LIGHTSPEED_PLATFORM_MIGRATION_TEST_URL;
if (!baseUrl) {
  throw new Error("LIGHTSPEED_PLATFORM_MIGRATION_TEST_URL is required");
}

const migrationsFolder = path.join(
  path.dirname(fileURLToPath(import.meta.url)),
  "..",
  "migrations",
);
const releaseMetadata = parseMetadata(
  await readFile(
    path.join(path.dirname(fileURLToPath(import.meta.url)), "..", "..", "..", "release", "metadata.env"),
    "utf8",
  ),
);
const upgradeFrom = releaseMetadata.LIGHTSPEED_PLATFORM_UPGRADE_FROM;
const schemaRevision = Number(releaseMetadata.LIGHTSPEED_PLATFORM_SCHEMA_REVISION);
if (!upgradeFrom || !Number.isSafeInteger(schemaRevision) || schemaRevision < 1) {
  throw new Error("release metadata has invalid platform migration compatibility");
}
const suffix = `${process.pid}_${Date.now()}`;
const emptyName = checkedIdentifier(`lightspeed_platform_empty_${suffix}`);
const upgradeName = checkedIdentifier(`lightspeed_platform_upgrade_${suffix}`);
const legacyName = checkedIdentifier(`lightspeed_platform_legacy_${suffix}`);
const admin = new pg.Client({ connectionString: baseUrl });
const previousMigrations = await mkdtemp(path.join(tmpdir(), "lightspeed-platform-migrations-"));
let adminConnected = false;

try {
  await admin.connect();
  adminConnected = true;
  await createDatabase(admin, emptyName);
  await createDatabase(admin, legacyName);

  await checkEmptyInstall(databaseUrl(baseUrl, emptyName));
  await checkLegacyLedger(databaseUrl(baseUrl, legacyName));
  const journal = await readJournal();
  if (journal.entries.length !== schemaRevision) {
    throw new Error("platform schema revision does not match the migration journal");
  }
  if (journal.entries.length === 1) {
    // A freshly rebased ledger has no earlier baseline to upgrade from; the
    // empty-install check is the whole gate until the next migration lands.
    if (journal.entries[0]?.tag !== upgradeFrom) {
      throw new Error("platform upgrade baseline must be the single ledger entry");
    }
    console.log("platform migrations: single baseline; upgrade check starts with the next migration");
  } else {
    await createDatabase(admin, upgradeName);
    await preparePreviousMigrations(previousMigrations, journal);
    await checkUpgrade(databaseUrl(baseUrl, upgradeName), previousMigrations, journal);
  }
} finally {
  if (adminConnected) {
    await dropDatabase(admin, emptyName);
    await dropDatabase(admin, upgradeName);
    await dropDatabase(admin, legacyName);
  }
  await admin.end().catch(() => undefined);
  await rm(previousMigrations, { recursive: true, force: true });
}

async function checkEmptyInstall(connectionString: string): Promise<void> {
  const handle = createDb(connectionString);
  try {
    await migrateDb(handle);
    await requirePlatformShape(handle.pool);
    await requireCompanyIdentityConstraints(handle.pool);
    await migrateDb(handle);
    await requireLedgerLength(handle.pool, schemaRevision);
  } finally {
    await handle.pool.end();
  }
}

async function checkLegacyLedger(connectionString: string): Promise<void> {
  const handle = createDb(connectionString);
  try {
    // A later timestamp would cause Drizzle to skip the entire new baseline.
    await handle.pool.query(`
      CREATE SCHEMA drizzle;
      CREATE TABLE drizzle.__drizzle_migrations (
        id serial PRIMARY KEY, hash text NOT NULL, created_at bigint
      );
      INSERT INTO drizzle.__drizzle_migrations (hash, created_at)
      VALUES ('legacy-baseline', 9223372036854775807);
    `);
    await assert.rejects(() => migrateDb(handle), /different migration baseline/);
    await requireLedgerLength(handle.pool, 1);
    await requireNoTable(handle.pool, "universes");
  } finally {
    await handle.pool.end();
  }
}

/// The platform database holds people and the universe mapping, nothing else:
/// better-auth tables plus universes, grants, settings, vault rules and MCP
/// sign-ins in progress. Bots, triggers, and events are core tables in the
/// Rust runtime's schema (crates/store-pg) and must never reappear here.
async function requirePlatformShape(pool: pg.Pool): Promise<void> {
  await requireTable(pool, "universes");
  await requireTable(pool, "user");
  await requireTable(pool, "organization");
  await requireTable(pool, "member");
  await requireTable(pool, "identity_audit");
  await requireTable(pool, "platform_settings");
  await requireTable(pool, "applications");
  await requireTable(pool, "application_endpoints");
  await requireColumn(pool, "oauth_apps", "application_id");
  await requireColumn(pool, "ingress_grants", "application_id");
  await requireColumn(pool, "ingress_grants", "organization_id");
  for (const table of ["apikey", "service_users", "credential_bindings", "federated_credentials", "organization_enrollments", "universe_grants", "device_code", "vault_rules", "universe_vault_choices", "mcp_oauth_sign_ins"]) {
    await requireTable(pool, table);
  }
  await requireColumn(pool, "user", "oidc_subject");
  await requireColumn(pool, "user", "directory_groups");
  for (const column of ["external_id", "provisioned_at", "provisioning_revision", "expected_issuer"]) {
    await requireColumn(pool, "user", column);
  }
  await requireColumn(pool, "universes", "runtime_configuration");
  await requireColumn(pool, "session", "access_version");
  await requireColumn(pool, "session", "session_kind");
  await requireColumn(pool, "universes", "handle");
  await requireColumn(pool, "universes", "access_policy");
  await requireColumn(pool, "organization", "membership_policy");
  await requireColumn(pool, "universes", "lightspeed_universe_id");
  await requireColumn(pool, "universes", "gateway_url", false);
  await requireColumn(pool, "universes", "icon");
  await requireColumn(pool, "universes", "icon_color");
  for (const table of [
    "bots",
    "bot_triggers",
    "bot_events",
    "bot_activity",
  ]) {
    await requireNoTable(pool, table);
  }
}

interface Journal {
  entries: Array<{ tag?: string }>;
}

async function readJournal(): Promise<Journal> {
  const journalFile = path.join(migrationsFolder, "meta", "_journal.json");
  const journal = JSON.parse(await readFile(journalFile, "utf8")) as { entries?: unknown };
  if (!Array.isArray(journal.entries) || journal.entries.length === 0) {
    throw new Error("migration journal has no entries");
  }
  return { entries: journal.entries as Journal["entries"] };
}

/// Upgrade check, generic over what the migrations contain: the baseline
/// ledger applies cleanly, then the remaining migrations apply on top and
/// the ledger ends at the current head. Table assertions stay for the
/// load-bearing tables; column-level drift belongs to the migrations.
async function checkUpgrade(
  connectionString: string,
  previousFolder: string,
  journal: Journal,
): Promise<void> {
  const handle = createDb(connectionString);
  try {
    await migrate(handle.db, { migrationsFolder: previousFolder });
    await requireTable(handle.pool, "universes");
    const baselineIndex = journal.entries.findIndex((entry) => entry.tag === upgradeFrom);
    await requireLedgerLength(handle.pool, baselineIndex + 1);
    await handle.pool.query(`INSERT INTO "user" (id, name, email) VALUES ('retained-user', 'Retained user', 'retained@example.test')`);
    // Exercise the populated database immediately before application hosting.
    await preparePreviousMigrations(previousFolder, journal, "0010_ingress_grants");
    await migrate(handle.db, { migrationsFolder: previousFolder });
    await handle.pool.query(`
      INSERT INTO organization (id, name, slug, created_at) VALUES ('org', 'Org', 'org', now());
      INSERT INTO oauth_client (id, client_id, name, disabled, redirect_uris)
        VALUES ('1', 'one', 'First', true, '{}'), ('2', 'two', NULL, false, '{}');
      INSERT INTO oauth_apps (client_id, organization_id, universe_scope, created_by)
        VALUES ('one', 'org', 'organization', 'owner'), ('two', 'org', 'selected', 'owner');
      INSERT INTO ingress_grants (digest, stage, universe_id, environment_id, origin, nonce_digest, expires_at)
        VALUES ('old', 'login', gen_random_uuid(), 'env', 'https://old.example', 'nonce', now());
    `);
    await migrateDb(handle);
    await requirePlatformShape(handle.pool);
    await requireLedgerLength(handle.pool, journal.entries.length);
    const apps = await handle.pool.query(`
      SELECT a.name, a.enabled, a.organization_id, a.created_by, a.universe_id
      FROM applications a JOIN oauth_apps o ON o.application_id = a.id ORDER BY o.client_id
    `);
    assert.deepEqual(apps.rows, [
      { name: "First", enabled: false, organization_id: "org", created_by: "owner", universe_id: null },
      { name: "two", enabled: true, organization_id: "org", created_by: "owner", universe_id: null },
    ]);
    assert.equal((await handle.pool.query("SELECT * FROM ingress_grants")).rowCount, 0);
    const publish = (clientId: string, environmentId: string | null, serviceId: string | null) => handle.pool.query(`
      INSERT INTO application_endpoints (application_id, origin, access, universe_id, environment_id, service_id)
      SELECT application_id, 'https://' || client_id || '.example', 'private',
        '11111111-1111-4111-8111-111111111111', $2, $3 FROM oauth_apps WHERE client_id = $1
    `, [clientId, environmentId, serviceId]);
    await assert.rejects(publish("one", null, null), { constraint: "application_endpoints_one_target" });
    await assert.rejects(publish("one", "env", "service"), { constraint: "application_endpoints_one_target" });
    await publish("one", "env", null);
    await assert.rejects(publish("two", "env", null), { constraint: "application_endpoints_environment_idx" });
    await publish("two", null, "service");
    const retained = await handle.pool.query(`SELECT identity_source, company_admitted, emergency_admin, access_version, directory_groups, external_id, provisioned_at, provisioning_revision, expected_issuer FROM "user" WHERE id = 'retained-user'`);
    const user = retained.rows[0];
    if (!user || user.identity_source !== "local" || user.company_admitted !== false || user.emergency_admin !== false || user.access_version !== 0 || JSON.stringify(user.directory_groups) !== "[]") {
      throw new Error("identity migration must retain local users without granting company or emergency access");
    }
    if (user.external_id !== null || user.provisioned_at !== null || user.provisioning_revision !== 0 || user.expected_issuer !== null) {
      throw new Error("provisioning migration must leave retained users unprovisioned");
    }
    await requireCompanyIdentityConstraints(handle.pool);
  } finally {
    await handle.pool.end();
  }
}

/// Company identities are whole issuer/subject pairs, directory ids and
/// company accounts are unique, and other providers keep Better Auth's
/// unconstrained account keys. Leaves no rows behind.
async function requireCompanyIdentityConstraints(pool: pg.Pool): Promise<void> {
  const client = await pool.connect();
  try {
    await client.query("BEGIN");
    const insertUser = (id: string, columns: Record<string, string | null> = {}) => client.query(
      `INSERT INTO "user" (id, name, email, oidc_issuer, oidc_subject, external_id, expected_issuer)
       VALUES ($1, $1, $1 || '@provisioning.test', $2, $3, $4, $5)`,
      [id, columns.issuer ?? null, columns.subject ?? null, columns.externalId ?? null, columns.expectedIssuer ?? null],
    );
    const insertAccount = (id: string, userId: string, providerId: string, accountId: string) => client.query(
      `INSERT INTO account (id, user_id, provider_id, account_id, updated_at) VALUES ($1, $2, $3, $4, now())`,
      [id, userId, providerId, accountId],
    );
    const rejects = async (constraint: string, statement: () => Promise<unknown>) => {
      await client.query("SAVEPOINT attempt");
      await assert.rejects(statement(), { constraint });
      await client.query("ROLLBACK TO SAVEPOINT attempt");
    };

    // A provisioned person who has not signed in: directory id and pinned
    // issuer, no subject yet.
    await insertUser("provisioned-pending", { externalId: "directory-1", expectedIssuer: "https://issuer.test" });
    const pending = await client.query(`SELECT provisioned_at, provisioning_revision FROM "user" WHERE id = 'provisioned-pending'`);
    assert.deepEqual(pending.rows, [{ provisioned_at: null, provisioning_revision: 0 }]);
    await rejects("user_external_id_unique", () => insertUser("provisioned-duplicate", { externalId: "directory-1" }));
    await rejects("user_oidc_identity_complete", () => insertUser("issuer-only", { issuer: "https://issuer.test" }));
    await rejects("user_oidc_identity_complete", () => insertUser("subject-only", { subject: "subject-1" }));
    await rejects("user_oidc_identity_complete", () => client.query(`UPDATE "user" SET oidc_issuer = 'https://issuer.test' WHERE id = 'provisioned-pending'`));
    await client.query(`UPDATE "user" SET oidc_issuer = 'https://issuer.test', oidc_subject = 'subject-1' WHERE id = 'provisioned-pending'`);

    await insertUser("company-other");
    await insertAccount("company-account", "provisioned-pending", "company-abc", "subject-1");
    await rejects("account_company_identity_idx", () => insertAccount("company-duplicate", "company-other", "company-abc", "subject-1"));
    await insertAccount("company-other-issuer", "company-other", "company-def", "subject-1");
    await insertAccount("local-account", "provisioned-pending", "credential", "shared");
    await insertAccount("local-duplicate", "company-other", "credential", "shared");
    await client.query("ROLLBACK");
  } catch (error) {
    await client.query("ROLLBACK").catch(() => undefined);
    throw error;
  } finally {
    client.release();
  }
}

async function requireLedgerLength(pool: pg.Pool, expected: number): Promise<void> {
  const result = await pool.query<{ count: string }>(
    "select count(*)::text as count from drizzle.__drizzle_migrations",
  );
  const actual = Number(result.rows[0]?.count ?? "0");
  if (actual !== expected) {
    throw new Error(`migration ledger has ${actual} entries, expected ${expected}`);
  }
}

async function preparePreviousMigrations(destination: string, journal: Journal, through = upgradeFrom): Promise<void> {
  const baselineIndex = journal.entries.findIndex((entry) => entry.tag === through);
  if (baselineIndex < 0 || baselineIndex === journal.entries.length - 1) {
    throw new Error("platform upgrade baseline must exist before the current migration");
  }
  const previousEntries = journal.entries.slice(0, baselineIndex + 1);
  await cp(path.join(migrationsFolder, "meta"), path.join(destination, "meta"), {
    recursive: true,
  });
  await writeFile(
    path.join(destination, "meta", "_journal.json"),
    `${JSON.stringify({ ...journal, entries: previousEntries }, null, 2)}\n`,
  );
  for (const entry of previousEntries) {
    if (!entry.tag) throw new Error("migration journal entry is missing its tag");
    await cp(
      path.join(migrationsFolder, `${entry.tag}.sql`),
      path.join(destination, `${entry.tag}.sql`),
    );
  }
}

/// information_schema instead of to_regclass: reserved identifiers
/// (better-auth's "user") trip regclass parsing.
async function tableExists(pool: pg.Pool, table: string): Promise<boolean> {
  const result = await pool.query<{ present: boolean }>(
    `select exists (
       select 1 from information_schema.tables
       where table_schema = 'public' and table_name = $1
     ) as present`,
    [table],
  );
  return result.rows[0]?.present === true;
}

async function requireTable(pool: pg.Pool, table: string): Promise<void> {
  if (!(await tableExists(pool, table))) {
    throw new Error(`migration did not create public.${table}`);
  }
}

async function requireNoTable(pool: pg.Pool, table: string): Promise<void> {
  if (await tableExists(pool, table)) {
    throw new Error(`migration left public.${table} in place`);
  }
}

async function requireColumn(pool: pg.Pool, table: string, column: string, expected = true): Promise<void> {
  const result = await pool.query<{ present: boolean }>(
    `select exists (
       select 1
       from information_schema.columns
       where table_schema = 'public' and table_name = $1 and column_name = $2
     ) as present`,
    [table, column],
  );
  if (result.rows[0]?.present !== expected) {
    throw new Error(`migration ${expected ? "did not create" : "did not remove"} public.${table}.${column}`);
  }
}

async function createDatabase(client: pg.Client, name: string): Promise<void> {
  await client.query(`CREATE DATABASE "${name}"`);
}

async function dropDatabase(client: pg.Client, name: string): Promise<void> {
  await client.query(`DROP DATABASE IF EXISTS "${name}" WITH (FORCE)`);
}

function databaseUrl(value: string, database: string): string {
  const url = new URL(value);
  url.pathname = `/${database}`;
  return url.toString();
}

function checkedIdentifier(value: string): string {
  if (!/^[a-z0-9_]+$/.test(value)) throw new Error("unsafe generated database name");
  return value;
}

function parseMetadata(value: string): Record<string, string> {
  return Object.fromEntries(
    value
      .split("\n")
      .filter((line) => line.length > 0 && !line.startsWith("#"))
      .map((line) => line.split(/=(.*)/s).slice(0, 2) as [string, string]),
  );
}
