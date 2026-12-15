import { relations, sql } from "drizzle-orm";
import { boolean, check, index, integer, jsonb, pgTable, primaryKey, text, timestamp, uniqueIndex, uuid } from "drizzle-orm/pg-core";
import { apikey, oauthClient, organization, session, user } from "./auth.js";

const createdAt = () => timestamp("created_at", { withTimezone: true }).defaultNow().notNull();
const updatedAt = () =>
  timestamp("updated_at", { withTimezone: true })
    .defaultNow()
    .$onUpdate(() => new Date())
    .notNull();

/// Deployment-wide settings changed by a Platform Admin. Only values set here
/// are stored; a setting without a row uses its environment value or default.
export const platformSettings = pgTable("platform_settings", {
  key: text("key").primaryKey(),
  value: jsonb("value").notNull(),
  updatedBy: text("updated_by"),
  updatedAt: updatedAt(),
});

// Attribution must survive deletion of the referenced identity or resource.
export const identityAudit = pgTable("identity_audit", {
  id: uuid("id").primaryKey().defaultRandom(),
  createdAt: createdAt(),
  actorId: text("actor_id"),
  action: text("action").notNull(),
  targetId: text("target_id"),
  universeId: text("universe_id"),
  outcome: text("outcome").notNull(),
  details: jsonb("details").$type<Record<string, string | boolean | null>>().default({}).notNull(),
}, (table) => [index("identity_audit_created_idx").on(table.createdAt)]);

/// A runtime universe belongs to one organization; creator identity is attribution only.
export const universes = pgTable("universes", {
  id: uuid("id").primaryKey().defaultRandom(),
  organizationId: text("organization_id")
    .notNull()
    .references(() => organization.id, { onDelete: "cascade" }),
  lightspeedUniverseId: uuid("lightspeed_universe_id").notNull().unique(),
  name: text("name").notNull(),
  handle: text("handle").notNull().unique(),
  createdBy: text("created_by"),
  accessPolicy: jsonb("access_policy").$type<{
    members?: { email?: string; issuer?: string; subject?: string; role: "owner" | "operator" | "contributor" | "viewer" }[];
    directoryGroupMappings?: { issuer: string; group: string; role: "owner" | "operator" | "contributor" | "viewer" }[];
  }>().default({}).notNull(),
  /// Last successful Runtime projection; declarations never replace manual members.
  runtimeConfiguration: jsonb("runtime_configuration").$type<Record<string, unknown>>().default({}).notNull(),
  icon: text("icon").default("orbit").notNull(),
  iconColor: text("icon_color").default("default").notNull(),
  status: text("status", { enum: ["provisioning", "active", "archived", "deleting"] })
    .default("active")
    .notNull(),
  /// Feature switches set away from their default (see the shared feature
  /// registry); an empty map is every feature at its default.
  features: jsonb("features").$type<Record<string, boolean>>().default({}).notNull(),
  /// The profile the web UI preselects for new sessions; null starts them
  /// without one. Not checked against the runtime's profiles: a profile
  /// deleted since is ignored by the UI.
  defaultProfileId: text("default_profile_id"),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
});

/** Independently enabled automation, owned by an organization rather than a human profile. */
export const serviceUsers = pgTable("service_users", {
  id: uuid("id").primaryKey().defaultRandom(),
  organizationId: text("organization_id").notNull().references(() => organization.id, { onDelete: "cascade" }),
  name: text("name").notNull(),
  enabled: boolean("enabled").default(true).notNull(),
  role: text("role", { enum: ["admin", "creator", "member"] }).default("member").notNull(),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [
  index("service_users_organization_idx").on(table.organizationId),
  // Documents name service users, so a name is unique in its organization.
  uniqueIndex("service_users_organization_name_idx").on(table.organizationId, table.name),
]);

/** Membership in the containing organization remains mandatory for every grant. */
export const universeGrants = pgTable("universe_grants", {
  id: uuid("id").primaryKey().defaultRandom(),
  universeId: uuid("universe_id").notNull().references(() => universes.id, { onDelete: "cascade" }),
  userId: text("user_id").references(() => user.id, { onDelete: "cascade" }),
  serviceUserId: uuid("service_user_id").references(() => serviceUsers.id, { onDelete: "cascade" }),
  role: text("role", { enum: ["owner", "operator", "contributor", "viewer"] }).notNull(),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [
  check("universe_grants_one_principal", sql`(${table.userId} IS NOT NULL) <> (${table.serviceUserId} IS NOT NULL)`),
  uniqueIndex("universe_grants_user_idx").on(table.universeId, table.userId),
  uniqueIndex("universe_grants_service_user_idx").on(table.universeId, table.serviceUserId),
]);

export interface CredentialRestrictions {
  organizationIds?: string[];
  universeIds?: string[];
  operations?: string[];
  readOnly?: boolean;
  allowUniverseCreation?: boolean;
  /** Declare service-user keys with supplied secrets; only a human creates keys otherwise. */
  allowServiceUserKeys?: boolean;
}

/** Protected association; caller-controlled Better Auth metadata never selects identity. */
export const credentialBindings = pgTable("credential_bindings", {
  keyId: text("key_id").primaryKey().references(() => apikey.id, { onDelete: "cascade" }),
  userId: text("user_id").references(() => user.id, { onDelete: "cascade" }),
  serviceUserId: uuid("service_user_id").references(() => serviceUsers.id, { onDelete: "cascade" }),
  restrictions: jsonb("restrictions").$type<CredentialRestrictions>().default({}).notNull(),
  createdBy: text("created_by").notNull(),
  createdAt: createdAt(),
}, (table) => [
  check("credential_bindings_one_principal", sql`(${table.userId} IS NOT NULL) <> (${table.serviceUserId} IS NOT NULL)`),
  index("credential_bindings_user_idx").on(table.userId),
  index("credential_bindings_service_user_idx").on(table.serviceUserId),
]);

/** Bind the verified issuer identifier, so reusing a configuration name cannot transfer authority. */
export const federatedCredentials = pgTable("federated_credentials", {
  id: uuid("id").primaryKey().defaultRandom(),
  serviceUserId: uuid("service_user_id").notNull().references(() => serviceUsers.id, { onDelete: "cascade" }),
  issuer: text("issuer").notNull(),
  subject: text("subject").notNull(),
  serviceAccountUid: text("service_account_uid"),
  restrictions: jsonb("restrictions").$type<CredentialRestrictions>().default({}).notNull(),
  createdAt: createdAt(),
  lastUsedAt: timestamp("last_used_at", { withTimezone: true }),
}, table => [
  uniqueIndex("federated_credentials_identity_idx").on(table.issuer, table.subject),
  index("federated_credentials_service_user_idx").on(table.serviceUserId),
]);

/** The enrollment outlives credential rotation and is released with its organization. */
export const organizationEnrollments = pgTable("organization_enrollments", {
  organizationId: text("organization_id").primaryKey().references(() => organization.id, { onDelete: "cascade" }),
  issuer: text("issuer").notNull(),
  subject: text("subject").notNull(),
  subjectPattern: text("subject_pattern").notNull(),
  createdAt: createdAt(),
}, table => [
  uniqueIndex("organization_enrollments_identity_idx").on(table.issuer, table.subject),
  index("organization_enrollments_rule_idx").on(table.issuer, table.subjectPattern),
]);

/// Where a shared vault applies: every Platform universe (deployment), the
/// universes of one organization, or those of every personal organization.
/// Required vaults are attached and locked; offered ones are chosen per
/// universe. The vault lives in the runtime, so its id has no foreign key.
export const vaultRules = pgTable("vault_rules", {
  id: uuid("id").primaryKey().defaultRandom(),
  vaultId: uuid("vault_id").notNull(),
  scope: text("scope", { enum: ["deployment", "organization", "personalOrganizations"] }).notNull(),
  organizationId: text("organization_id").references(() => organization.id, { onDelete: "cascade" }),
  mode: text("mode", { enum: ["required", "offered"] }).notNull(),
  /// Orders required vaults within one scope; lower first.
  position: integer("position").default(0).notNull(),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [
  check("vault_rules_organization_scope", sql`(${table.organizationId} IS NOT NULL) = (${table.scope} = 'organization')`),
  // One rule per vault and scope; deployment and personal rules have no organization.
  uniqueIndex("vault_rules_vault_scope_uidx").on(table.vaultId, table.scope, sql`coalesce(${table.organizationId}, '')`),
  index("vault_rules_organization_idx").on(table.organizationId),
]);

/// The offered vaults a universe's admin chose, in order. A choice of a vault
/// no longer offered to the universe is ignored and purged when rules change.
export const universeVaultChoices = pgTable("universe_vault_choices", {
  universeId: uuid("universe_id").notNull().references(() => universes.id, { onDelete: "cascade" }),
  vaultId: uuid("vault_id").notNull(),
  position: integer("position").notNull(),
  createdAt: createdAt(),
}, (table) => [
  primaryKey({ columns: [table.universeId, table.vaultId] }),
  index("universe_vault_choices_vault_idx").on(table.vaultId),
]);

/// Runtime registrations are identified by provider id. Only Platform rules
/// and owner choices determine a managed universe's bindings.
export const environmentProviderRules = pgTable("environment_provider_rules", {
  id: uuid("id").primaryKey().defaultRandom(),
  providerId: text("provider_id").notNull(),
  scope: text("scope", { enum: ["deployment", "organization", "personalOrganizations"] }).notNull(),
  organizationId: text("organization_id").references(() => organization.id, { onDelete: "cascade" }),
  mode: text("mode", { enum: ["required", "offered"] }).notNull(),
}, (table) => [
  check("environment_provider_rules_organization_scope", sql`(${table.organizationId} IS NOT NULL) = (${table.scope} = 'organization')`),
  uniqueIndex("environment_provider_rules_scope_uidx").on(table.providerId, table.scope, sql`coalesce(${table.organizationId}, '')`),
]);

export const universeProviderChoices = pgTable("universe_provider_choices", {
  universeId: uuid("universe_id").notNull().references(() => universes.id, { onDelete: "cascade" }),
  providerId: text("provider_id").notNull(),
}, (table) => [
  primaryKey({ columns: [table.universeId, table.providerId] }),
  index("universe_provider_choices_provider_idx").on(table.providerId),
]);

/// A missing row is pending, including after a crash during universe creation.
export const universeProviderSync = pgTable("universe_provider_sync", {
  universeId: uuid("universe_id").primaryKey().references(() => universes.id, { onDelete: "cascade" }),
  status: text("status", { enum: ["pending", "synced", "failed"] }).notNull(),
  error: text("error"),
  updatedAt: updatedAt(),
});

/// A universe template: a stored document of universe resources (credentials
/// without values, model defaults, MCP servers, workspaces with files,
/// profiles) and the shared vaults they need, that the Platform installs in
/// every universe it is linked to and keeps equal to the template, or copies
/// once into it for a starter rule. `content` holds the sections only;
/// `contentHash` is the SHA-256 of their canonical JSON and is what a link
/// compares against.
///
/// A template deleted with removal keeps its row, with `deletedAt` set,
/// until every link's removal has finished; only the removal apply still
/// sees it. Its handle is free at once, so the handle is unique among live
/// templates only.
///
/// A row with `universeId` set is that universe's document install: the
/// resource sections of its universe document, applied through the same
/// engine and always taking over. It has no rules, an internal handle the
/// public operations refuse, and is never listed as a template. `starter`
/// has a meaning only there: the document is copied once instead of managed.
export const templates = pgTable("templates", {
  id: uuid("id").primaryKey().defaultRandom(),
  handle: text("handle").notNull(),
  universeId: uuid("universe_id").references(() => universes.id, { onDelete: "cascade" }),
  starter: boolean("starter").default(false).notNull(),
  displayName: text("display_name"),
  description: text("description"),
  tags: jsonb("tags").$type<string[]>().default([]).notNull(),
  metadata: jsonb("metadata").$type<Record<string, string>>().default({}).notNull(),
  content: jsonb("content").$type<Record<string, unknown>>().default({}).notNull(),
  contentHash: text("content_hash").notNull(),
  updatedBy: text("updated_by"),
  deletedAt: timestamp("deleted_at", { withTimezone: true }),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [
  uniqueIndex("templates_handle_uidx").on(table.handle).where(sql`${table.deletedAt} IS NULL`),
  uniqueIndex("templates_universe_uidx").on(table.universeId).where(sql`${table.universeId} IS NOT NULL`),
  check("templates_starter_document", sql`NOT ${table.starter} OR ${table.universeId} IS NOT NULL`),
]);

/// Where a template applies, with the scopes and modes of vault rules.
/// `takeOver` lets a required template replace a resource that already holds
/// one of its ids and that no template owns. `starter` hands the template out
/// as a copy instead of installing it: free ids are created once and nothing
/// is owned afterwards, so a starter never takes over.
export const templateRules = pgTable("template_rules", {
  id: uuid("id").primaryKey().defaultRandom(),
  templateId: uuid("template_id").notNull().references(() => templates.id, { onDelete: "cascade" }),
  scope: text("scope", { enum: ["deployment", "organization", "personalOrganizations"] }).notNull(),
  organizationId: text("organization_id").references(() => organization.id, { onDelete: "cascade" }),
  mode: text("mode", { enum: ["required", "offered"] }).notNull(),
  takeOver: boolean("take_over").default(false).notNull(),
  starter: boolean("starter").default(false).notNull(),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [
  check("template_rules_organization_scope", sql`(${table.organizationId} IS NOT NULL) = (${table.scope} = 'organization')`),
  check("template_rules_take_over_required", sql`NOT ${table.takeOver} OR ${table.mode} = 'required'`),
  check("template_rules_starter_no_take_over", sql`NOT (${table.starter} AND ${table.takeOver})`),
  uniqueIndex("template_rules_template_scope_uidx").on(table.templateId, table.scope, sql`coalesce(${table.organizationId}, '')`),
  index("template_rules_organization_idx").on(table.organizationId),
]);

/// The offered templates a universe's Owner linked.
export const universeTemplateChoices = pgTable("universe_template_choices", {
  universeId: uuid("universe_id").notNull().references(() => universes.id, { onDelete: "cascade" }),
  templateId: uuid("template_id").notNull().references(() => templates.id, { onDelete: "cascade" }),
  takeOver: boolean("take_over").default(false).notNull(),
  createdAt: createdAt(),
}, (table) => [
  primaryKey({ columns: [table.universeId, table.templateId] }),
  index("universe_template_choices_template_idx").on(table.templateId),
]);

/// One row per link between a template and a universe: the applied state.
/// An installed link is out of date when `appliedHash` differs from the
/// template's `contentHash`; `pending` and `removing` links are picked up by
/// the background loop. `copied` is a starter copy that was made: it keeps the
/// hash and time of the copy so a required rule copies once, owns nothing
/// and is never applied again in the background. `removing` is an uninstall
/// whose resources are still being removed; the row goes once they are.
export const universeTemplates = pgTable("universe_templates", {
  universeId: uuid("universe_id").notNull().references(() => universes.id, { onDelete: "cascade" }),
  templateId: uuid("template_id").notNull().references(() => templates.id, { onDelete: "cascade" }),
  appliedHash: text("applied_hash"),
  status: text("status", { enum: ["pending", "applied", "incomplete", "copied", "removing"] }).default("pending").notNull(),
  /// The latest request to apply the link: new with the link, and replaced
  /// each time it is set to be applied again. An apply settles the link only
  /// while the request it started from is still the latest.
  applyRequest: uuid("apply_request").defaultRandom().notNull(),
  report: jsonb("report").$type<Record<string, unknown>>(),
  attempts: integer("attempts").default(0).notNull(),
  nextAttemptAt: timestamp("next_attempt_at", { withTimezone: true }),
  appliedAt: timestamp("applied_at", { withTimezone: true }),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [
  primaryKey({ columns: [table.universeId, table.templateId] }),
  index("universe_templates_template_idx").on(table.templateId),
  index("universe_templates_due_idx").on(table.status, table.nextAttemptAt),
]);

/// The ownership record: which template manages which resource in a
/// universe. One owner per (kind, resource id); `path` is always empty. A
/// `workspace` row owns the whole workspace; whether its contents are managed
/// or open is read from the owner's stored content. A row with a null
/// `entryHash` is a claim whose write has not been confirmed yet.
export const universeTemplateResources = pgTable("universe_template_resources", {
  universeId: uuid("universe_id").notNull().references(() => universes.id, { onDelete: "cascade" }),
  kind: text("kind", { enum: ["credential", "modelDefault", "mcpServer", "profile", "workspace"] }).notNull(),
  resourceId: text("resource_id").notNull(),
  path: text("path").default("").notNull(),
  templateId: uuid("template_id").notNull().references(() => templates.id, { onDelete: "cascade" }),
  entryHash: text("entry_hash"),
  /// The runtime revision the last write returned, for resources that have one.
  revision: integer("revision"),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [
  primaryKey({ columns: [table.universeId, table.kind, table.resourceId, table.path] }),
  index("universe_template_resources_link_idx").on(table.universeId, table.templateId),
]);

/// The authorization server settings an MCP sign-in obtained tokens with;
/// the credential it creates carries them so the runtime can refresh.
export interface McpOAuthSignInAuthorization {
  issuer: string;
  authorizationEndpoint: string;
  tokenEndpoint: string;
  scopesSupported: string[];
  clientId: string;
  clientSecret?: string;
  tokenEndpointAuthMethod: "clientSecretBasic" | "clientSecretPost" | "none";
  /// The server advertised RFC 9207, so its callback must carry `iss`.
  issParameterSupported: boolean;
}

/// A user's sign-in to an MCP server, from its start until the browser
/// returns. Rows live minutes: the code verifier and any client secret are
/// cleared when the sign-in finishes, and expired rows are deleted when a
/// later sign-in starts. The server and credential live in the runtime, so
/// their ids have no foreign key.
export const mcpOAuthSignIns = pgTable("mcp_oauth_sign_ins", {
  id: uuid("id").primaryKey().defaultRandom(),
  universeId: uuid("universe_id").notNull().references(() => universes.id, { onDelete: "cascade" }),
  userId: text("user_id").notNull().references(() => user.id, { onDelete: "cascade" }),
  serverId: text("server_id").notNull(),
  /// The server's revision at start; the callback binds only to that revision.
  serverRevision: integer("server_revision").notNull(),
  /// SHA-256 hex of the OAuth `state`; the state itself is never stored.
  stateHash: text("state_hash").notNull().unique(),
  codeVerifier: text("code_verifier"),
  redirectUri: text("redirect_uri").notNull(),
  resource: text("resource").notNull(),
  scopes: jsonb("scopes").$type<string[]>().default([]).notNull(),
  authorization: jsonb("authorization").$type<McpOAuthSignInAuthorization>().notNull(),
  status: text("status", { enum: ["pending", "completed", "failed"] }).default("pending").notNull(),
  credentialId: text("credential_id"),
  error: text("error"),
  expiresAt: timestamp("expires_at", { withTimezone: true }).notNull(),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [index("mcp_oauth_sign_ins_expires_idx").on(table.expiresAt)]);

export const universesRelations = relations(universes, ({ one }) => ({
  organization: one(organization, {
    fields: [universes.organizationId],
    references: [organization.id],
  }),
}));

// Applications share one identity across hosting and OAuth. Universe IDs here
// and on endpoints are runtime IDs, as used in ingress and OAuth scopes.
export const applications = pgTable("applications", {
  id: uuid("id").defaultRandom().primaryKey(),
  organizationId: text("organization_id").notNull().references(() => organization.id, { onDelete: "cascade" }),
  universeId: uuid("universe_id").references(() => universes.lightspeedUniverseId, { onDelete: "cascade" }),
  name: text("name").notNull(),
  enabled: boolean("enabled").default(true).notNull(),
  createdBy: text("created_by").notNull(),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, table => [
  index("applications_organization_idx").on(table.organizationId),
  index("applications_universe_idx").on(table.universeId),
]);

export const applicationEndpoints = pgTable("application_endpoints", {
  id: uuid("id").defaultRandom().primaryKey(),
  applicationId: uuid("application_id").notNull().unique().references(() => applications.id, { onDelete: "cascade" }),
  origin: text("origin").notNull().unique(),
  access: text("access", { enum: ["private", "public"] }).notNull(),
  universeId: uuid("universe_id"),
  environmentId: text("environment_id"),
  serviceId: text("service_id"),
  createdAt: createdAt(),
}, table => [
  check("application_endpoints_access", sql`${table.access} IN ('private', 'public')`),
  check("application_endpoints_one_target", sql`
    (${table.environmentId} IS NOT NULL AND ${table.universeId} IS NOT NULL AND ${table.serviceId} IS NULL)
    OR (${table.environmentId} IS NULL AND ${table.serviceId} IS NOT NULL)
  `),
  uniqueIndex("application_endpoints_environment_idx").on(table.universeId, table.environmentId),
]);

/// An app an organization registered for "Sign in with Lightspeed": the
/// organization's side of a Better Auth OAuth client. The client authenticates
/// with its secret; this row decides what its tokens reach. A token acts as
/// the signed-in person and never reaches beyond `universeScope`, inside this
/// organization only; the person's own current access decides the rest.
/// `selected` names the universes by runtime universe id; `organization`
/// covers every universe the organization has now or creates later.
export const oauthApps = pgTable("oauth_apps", {
  applicationId: uuid("application_id").notNull().unique().references(() => applications.id, { onDelete: "cascade" }),
  clientId: text("client_id").primaryKey().references(() => oauthClient.clientId, { onDelete: "cascade" }),
  organizationId: text("organization_id").notNull().references(() => organization.id, { onDelete: "cascade" }),
  universeScope: text("universe_scope", { enum: ["selected", "organization"] }).notNull(),
  universeIds: jsonb("universe_ids").$type<string[]>().default([]).notNull(),
  createdBy: text("created_by").notNull(),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [index("oauth_apps_organization_idx").on(table.organizationId)]);

/// A person's authorization of an app, written each time the Platform issues
/// the app an authorization code for them. A token is honoured only while its
/// grant exists and the person's access version still matches the one the
/// grant recorded, so signing the person out everywhere, suspending them, or
/// widening the app's reach requires a fresh authorization.
export const oauthAppGrants = pgTable("oauth_app_grants", {
  clientId: text("client_id").notNull().references(() => oauthApps.clientId, { onDelete: "cascade" }),
  userId: text("user_id").notNull().references(() => user.id, { onDelete: "cascade" }),
  accessVersion: integer("access_version").notNull(),
  createdAt: createdAt(),
  updatedAt: updatedAt(),
}, (table) => [primaryKey({ columns: [table.clientId, table.userId] }), index("oauth_app_grants_user_idx").on(table.userId)]);

// Each transition replaces the lookup digest, consuming the previous bearer
// atomically. Only the browser session id (never its token) links to Better Auth.
export const ingressGrants = pgTable("ingress_grants", {
  digest: text("digest").primaryKey(),
  stage: text("stage", { enum: ["login", "code", "session"] }).notNull(),
  applicationId: uuid("application_id").notNull(),
  organizationId: text("organization_id").notNull(),
  universeId: uuid("universe_id"),
  environmentId: text("environment_id"),
  origin: text("origin").notNull(),
  nonceDigest: text("nonce_digest").notNull(),
  returnPath: text("return_path"),
  sessionId: text("session_id").references(() => session.id, { onDelete: "cascade" }),
  expiresAt: timestamp("expires_at", { withTimezone: true }).notNull(),
}, table => [index("ingress_grants_expiry_idx").on(table.expiresAt), index("ingress_grants_session_idx").on(table.sessionId)]);
