import { z } from "zod";
import { CREDENTIAL_OPERATIONS, credentialRestrictionsSchema } from "./credential-api.js";
import { SESSION_OPERATIONS, platformSessionViewSchema } from "./session-api.js";
import { OAUTH_APP_OPERATIONS } from "./oauth-app-api.js";
import { USER_OPERATIONS } from "./user-api.js";
import { baseUniverseRoleSchema, deploymentActionSchema, organizationActionSchema, organizationRoleSchema, universeRoleSchema } from "./access.js";
import { MAX_TEMPLATE_PATH_LENGTH, normaliseTemplatePath, pathsOverlap, TEMPLATE_TEXT_NUL_MESSAGE, templateFileBytes, templateFileCount, templateTextStorable } from "./template-files.js";
import { workspaceIdSchema } from "./workspace-transfers.js";

/** Platform's extension to common connection discovery; core owns the common fields. */
export const platformConnectionDetailsSchema = z.object({
  principal: platformSessionViewSchema.shape.principal.omit({ email: true }).extend({
    platformAdmin: z.boolean().describe("Whether the principal is a Platform Admin. Credential restrictions still apply to every operation."),
    deploymentActions: z.array(deploymentActionSchema).optional().describe("The deployment actions the principal holds: all of them for a Platform Admin, those the federation file gives a deployment workload, none otherwise. Credential restrictions still apply. An older Platform leaves this out; clients then fall back to platformAdmin."),
  }),
  credential: platformSessionViewSchema.shape.credential,
  organizations: z.array(z.object({ id: z.string(), name: z.string(), role: organizationRoleSchema })),
  restrictions: credentialRestrictionsSchema,
});
export type PlatformConnectionDetails = z.infer<typeof platformConnectionDetailsSchema>;
export const principalRefSchema = z.object({ kind: z.enum(["user", "serviceUser"]), id: z.string().min(1) }).strict();
export type PrincipalRef = z.infer<typeof principalRefSchema>;
const universeRole = universeRoleSchema;
const id = z.string().min(1);
const name = z.string().trim().min(1).max(120);
const handle = z.string().regex(/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/);
const companyUser = USER_OPERATIONS["platform/users/put"].params.shape;
const byEmail = z.strictObject({ email: companyUser.email });
const bySubject = companyUser.identity.unwrap();
const byExternalId = z.strictObject({ externalId: companyUser.externalId });
const byUserId = z.strictObject({ userId: USER_OPERATIONS["platform/users/get"].params.shape.userId.unwrap() });
export const personReferenceSchema = z.union([byEmail, bySubject, byExternalId, byUserId]);
export type PersonReference = z.infer<typeof personReferenceSchema>;

const personalOwner = z.union([
  byUserId, byExternalId, bySubject,
  // Only a personal declaration can provision a missing company account.
  byEmail.extend({ name: companyUser.name.optional(), externalId: companyUser.externalId.optional(), identity: companyUser.identity }),
]).describe("Find a person by email, issuer and subject, Platform user ID or directory external ID. An email can also provision a company user before first sign-in.");
const timestamp = z.string().datetime();

function declaredPolicy<T extends z.ZodType>(role: T) {
  const member = z.union([
    byEmail.extend({ role }), bySubject.extend({ role }), byExternalId.extend({ role }), byUserId.extend({ role }),
  ]);
  return z.strictObject({
    members: z.array(member).max(1000).optional(),
    directoryGroupMappings: z.array(z.strictObject({ issuer: z.string().url(), group: id, role })).max(1000).optional(),
  });
}
const organizationPolicy = declaredPolicy(organizationRoleSchema);
export const universeAccessPolicySchema = declaredPolicy(universeRole);
export type OrganizationMembershipPolicy = z.infer<typeof organizationPolicy>;
export type UniverseAccessPolicy = z.infer<typeof universeAccessPolicySchema>;
const universeQuotaSchema = z.number().int().min(0).max(100000);

/** Deployment-wide settings a Platform Admin can change. A value in the
 * deployment's environment wins and cannot be changed through the API;
 * otherwise a value set through the API applies, and otherwise the built-in
 * default. */
export const PLATFORM_SETTINGS = {
  personalOrganizations: { environmentVariable: "LIGHTSPEED_PLATFORM_PERSONAL_ORGANIZATIONS", defaultValue: true, schema: z.boolean() },
  personalUniverseQuota: { environmentVariable: "LIGHTSPEED_PLATFORM_PERSONAL_UNIVERSE_QUOTA", defaultValue: 25, schema: universeQuotaSchema },
  sharedUniverseQuota: { environmentVariable: "LIGHTSPEED_PLATFORM_SHARED_UNIVERSE_QUOTA", defaultValue: 100, schema: universeQuotaSchema },
  /** Reserve creating, rotating and declaring environment registration keys,
   * the operations that yield a secret, to Organization Admins. */
  registrationKeysAdminOnly: { environmentVariable: "LIGHTSPEED_PLATFORM_REGISTRATION_KEYS_ADMIN_ONLY", defaultValue: false, schema: z.boolean() },
} as const;
export type PlatformSettingKey = keyof typeof PLATFORM_SETTINGS;
export type PlatformSettings = { [K in PlatformSettingKey]: z.infer<(typeof PLATFORM_SETTINGS)[K]["schema"]> };
export const platformSettingKeySchema = z.enum(["personalOrganizations", "personalUniverseQuota", "sharedUniverseQuota", "registrationKeysAdminOnly"]);
const platformSettingValueSchema = z.union([z.boolean(), z.number().int()]);
export const platformSettingViewSchema = z.object({
  key: platformSettingKeySchema,
  value: platformSettingValueSchema.describe("The value in effect."),
  source: z.enum(["environment", "platform", "default"]).describe("Where the value comes from: the deployment's environment (which cannot be changed here), a value set here, or the built-in default."),
  defaultValue: platformSettingValueSchema,
  environmentVariable: z.string().describe("The environment variable that sets this value for the whole deployment."),
  updatedAt: timestamp.nullable().describe("When the value set here was last changed."),
});
export const platformSettingPutSchema = z.object({
  key: platformSettingKeySchema,
  value: platformSettingValueSchema.nullable().describe("The new value; null returns the setting to its default."),
}).strict();
export const organizationViewSchema = z.object({ id, name, handle: id.describe("The organization's deployment-unique name."), personal: z.boolean(), role: organizationRoleSchema.nullable().describe("The highest organization role the caller holds, for display."), direct: z.boolean().optional().describe("Whether the caller holds a role here itself, rather than only through platform administration. Absent means it does."), actions: z.array(organizationActionSchema).describe("What the caller may do in the organization: the union of every role it holds there."), universeQuota: z.number().int().nonnegative().describe("How many universes the organization may hold."), universeQuotaSource: z.enum(["organization", "deployment"]).describe("Whether the organization has its own universe limit, or follows the deployment default for its kind."), canCreateUniverse: z.boolean().describe("Whether the caller may create a universe here now: it holds createUniverse and the organization is under its universe limit."), universeCount: z.number().int().nonnegative().optional(), baseUniverseRole: baseUniverseRoleSchema.nullable().describe("The universe role every member person holds on every universe in the organization; null gives members access only through grants."), defaultProtected: z.boolean(), requireProtected: z.boolean(), membershipPolicy: organizationPolicy.optional(), enrollment: z.object({ issuer: id, subject: id, subjectPattern: id }).optional(), createdAt: timestamp });
/** The shared organization directory for deployment workloads managing vaults, templates or memberships. */
export const organizationReferenceSchema = z.object({ id, name, handle: id.describe("The organization's deployment-unique name.") });
export const organizationCreateSchema = z.object({ name, handle, initialAdminUserId: id.optional(), universeQuota: universeQuotaSchema.nullable().optional().describe("The organization's own universe limit; omitted or null follows the deployment default."), baseUniverseRole: baseUniverseRoleSchema.nullable().optional(), defaultProtected: z.boolean().optional(), requireProtected: z.boolean().optional() }).strict();
export const organizationUpdateSchema = z.object({ name: name.optional(), universeQuota: universeQuotaSchema.nullable().optional().describe("The organization's own universe limit; null returns it to the deployment default."), baseUniverseRole: baseUniverseRoleSchema.nullable().optional(), defaultProtected: z.boolean().optional(), requireProtected: z.boolean().optional(), membershipPolicy: organizationPolicy.optional() }).strict();
export const organizationMemberPutSchema = z.object({ userId: id, role: organizationRoleSchema.default("member") }).strict();
export const organizationMemberViewSchema = z.object({ id, userId: id, name: z.string(), email: z.string(), role: organizationRoleSchema, added: z.boolean().describe("Holds an explicit membership that an admin added; removing the member removes it."), declared: z.boolean().describe("The organization's membership policy or a directory group grants membership; only changing that policy removes it."), createdAt: timestamp });
const federatedIdentity = z.object({
  issuer: z.string().min(1), subject: z.string().min(1).max(1024),
  serviceAccountUid: z.string().min(1).max(256).nullable().optional(), restrictions: credentialRestrictionsSchema.optional(),
}).strict();
const federatedCredentialView = federatedIdentity.extend({
  id: z.uuid(), lastUsedAt: timestamp.nullable(), restrictions: credentialRestrictionsSchema,
});
const federationOwner = { organizationId: id, serviceUserId: z.uuid() };
const federatedPath = "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}/federated-credentials";
export const serviceUserViewSchema = z.object({ id, organizationId: id, name, enabled: z.boolean(), role: organizationRoleSchema, createdAt: timestamp, federatedCredentials: z.array(federatedIdentity).optional() });
export const serviceUserCreateSchema = z.object({ name, role: organizationRoleSchema.default("member") }).strict();
export const serviceUserUpdateSchema = z.object({ name: name.optional(), enabled: z.boolean().optional(), role: organizationRoleSchema.optional() }).strict();
export const universeGrantPutSchema = z.object({ principal: principalRefSchema, role: universeRole }).strict();
export const universeGrantViewSchema = z.object({ id, universeId: id, principal: principalRefSchema, role: universeRole, name: z.string(),
  /** False once the principal has left the organization or been disabled: the grant then gives nothing and does not count as an Owner. */
  active: z.boolean(), createdAt: timestamp });
export const organizationUniverseCreateSchema = z.object({
  universeId: z.uuid().optional(), name, handle: handle.optional(), initialOwner: principalRefSchema.optional(),
  metadata: z.record(z.string(), z.string()).optional(),
  protected: z.boolean().optional(), expiresAtMs: z.number().int().safe().nonnegative().nullable().optional(),
}).strict();
export const organizationUniverseAdoptSchema = z.object({ lightspeedUniverseId: z.uuid(), name, initialOwner: principalRefSchema }).strict();
export const universeLifecycleUpdateSchema = z.object({ name: name.optional(), status: z.enum(["active", "archived"]).optional(), metadata: z.record(z.string(), z.string()).optional(), protected: z.boolean().optional(), expiresAtMs: z.number().int().safe().nonnegative().nullable().optional() }).strict();
export const platformUniverseViewSchema = z.object({
  id, organizationId: id, lightspeedUniverseId: id, name, handle: id,
  role: universeRole, organizationRole: organizationRoleSchema.nullable(), status: z.enum(["provisioning", "active", "archived", "deleting"]),
  protected: z.boolean(), expiresAtMs: z.number().nullable(), createdBy: z.string().nullable(),
  features: z.record(z.string(), z.boolean()), icon: z.string(), iconColor: z.string(),
  runtimeConfiguration: z.record(z.string(), z.unknown()), createdAt: timestamp, updatedAt: timestamp,
});

/** A universe uses at most this many shared vaults besides its own. */
export const MAX_SHARED_UNIVERSE_VAULTS = 7;
/** Distribution rules for shared vaults, templates and environment providers. */
export const distributionScopeSchema = z.enum(["deployment", "organization", "personalOrganizations"]);
export const distributionModeSchema = z.enum(["required", "offered"]);
export type DistributionScope = z.infer<typeof distributionScopeSchema>;
export type DistributionMode = z.infer<typeof distributionModeSchema>;
export const vaultRuleScopeSchema = distributionScopeSchema;
export const vaultRuleModeSchema = distributionModeSchema;
const distributionRule = {
  scope: distributionScopeSchema,
  organization: id.optional().describe("Organization id or handle; required for, and only for, the organization scope."),
  mode: distributionModeSchema,
};
function checkScope(rule: { scope: DistributionScope; organization?: string }, context: z.RefinementCtx) {
  if ((rule.organization !== undefined) !== (rule.scope === "organization")) {
    context.addIssue({ code: "custom", path: ["organization"], message: rule.scope === "organization" ? "The organization scope names an organization." : "Only the organization scope names an organization." });
  }
}
export const vaultRuleInputSchema = z.object({
  ...distributionRule,
  position: z.number().int().min(0).max(1000).optional().describe("Orders required vaults within one scope; lower first. Default 0."),
}).strict().superRefine(checkScope);
export const vaultRuleViewSchema = z.object({
  vaultId: id, scope: vaultRuleScopeSchema,
  organizationId: id.nullable(), organizationHandle: z.string().nullable(),
  mode: vaultRuleModeSchema, position: z.number().int(),
});
export const universeVaultChangeSchema = z.object({
  universeId: id.describe("Platform universe id"), handle: z.string(), organizationId: id,
  before: z.array(id).describe("Shared vault ids before, in lookup order"),
  after: z.array(id).describe("Shared vault ids after, in lookup order"),
});
export const universeVaultEntrySchema = z.object({
  vaultId: id, handle: z.string(), displayName: z.string().nullable(),
  mode: vaultRuleModeSchema, scope: vaultRuleScopeSchema,
  chosen: z.boolean().describe("For an offered vault: whether the universe chose it. Always false for a required vault."),
  attached: z.boolean().describe("Whether the vault is in the universe's list."),
  position: z.number().int().nullable().describe("1-based place in the universe's shared vaults, or null when not attached."),
  templates: z.array(z.object({ templateId: id, handle: z.string(), displayName: z.string().nullable() }))
    .describe("The templates installed in the universe that list the vault, in link order. A vault attached only because of them is attached but not chosen."),
});
export type VaultRuleScope = z.infer<typeof vaultRuleScopeSchema>;
export type VaultRuleMode = z.infer<typeof vaultRuleModeSchema>;
export type VaultRuleInput = z.infer<typeof vaultRuleInputSchema>;
export type VaultRuleView = z.infer<typeof vaultRuleViewSchema>;
export type UniverseVaultChange = z.infer<typeof universeVaultChangeSchema>;
export type UniverseVaultEntry = z.infer<typeof universeVaultEntrySchema>;
export const environmentProviderRuleInputSchema = z.object(distributionRule).strict().superRefine(checkScope);
export const environmentProviderRuleViewSchema = z.object({
  providerId: id, scope: distributionScopeSchema, mode: distributionModeSchema,
  organizationId: id.nullable(), organizationHandle: z.string().nullable(),
});
export const universeEnvironmentProviderEntrySchema = z.object({
  providerId: id, displayName: z.string().nullable(), scope: distributionScopeSchema,
  mode: distributionModeSchema, chosen: z.boolean(), attached: z.boolean(),
});
export const providerSyncStatusSchema = z.object({
  status: z.enum(["pending", "synced", "failed"]), error: z.string().nullable(),
});
export const universeEnvironmentProviderChangeSchema = z.object({
  universeId: id, handle: z.string(), organizationId: id, before: z.array(id), after: z.array(id),
  affectedEnvironments: z.number().int().nonnegative().nullable().describe("Existing environments affected by revocation, or null if the inventory is unavailable."),
});
const providerRules = { providerId: id, rules: z.array(environmentProviderRuleViewSchema) };
const providerChoices = { providers: z.array(universeEnvironmentProviderEntrySchema), sync: providerSyncStatusSchema };
export type EnvironmentProviderRuleInput = z.infer<typeof environmentProviderRuleInputSchema>;
export type EnvironmentProviderRuleView = z.infer<typeof environmentProviderRuleViewSchema>;
export type UniverseEnvironmentProviderEntry = z.infer<typeof universeEnvironmentProviderEntrySchema>;
export type ProviderSyncStatus = z.infer<typeof providerSyncStatusSchema>;
export type UniverseEnvironmentProviderChange = z.infer<typeof universeEnvironmentProviderChangeSchema>;

/** Universe templates: the limits of one template and of the templates linked to one universe. */
export const MAX_TEMPLATE_RULES = 50;
/** Entries across all sections: each model default slot and each workspace counts as one; vaults do not. */
export const MAX_TEMPLATE_ENTRIES = 200;
/** The canonical JSON of a template's content, inlined files included. */
export const MAX_TEMPLATE_BYTES = 2 * 1024 * 1024;
/** The decoded size of one file in a template's workspaces. */
export const MAX_TEMPLATE_FILE_BYTES = 256 * 1024;
/** Files across a template's workspaces, those inside directory entries included. */
export const MAX_TEMPLATE_FILES = 1000;
/** The bytes a template's workspace snapshots hold together, read from
 * their manifests in the template store when the template is put. Files
 * given inline are bounded by the limits above instead. */
export const MAX_TEMPLATE_SNAPSHOT_BYTES = 16 * 1024 ** 3;
/** The files a template's workspace snapshots hold together. */
export const MAX_TEMPLATE_SNAPSHOT_FILES = 100_000;
export const MAX_UNIVERSE_TEMPLATES = 16;
export const MAX_TEMPLATE_TAGS = 16;
/** The kinds of resource a template manages, as the ownership record holds
 * them. The order is for display; the apply and removal orders are the
 * engine's. A `workspace` is owned whole; its resource id is the workspace
 * id. */
export const TEMPLATE_RESOURCE_KINDS = ["credential", "modelDefault", "mcpServer", "profile", "workspace"] as const;
export const templateResourceKindSchema = z.enum(TEMPLATE_RESOURCE_KINDS);
/** The kinds a plan or a report names: the managed kinds, plus a shared
 * `vault` the template attaches (its resource id is the vault as the
 * template writes it), which is never owned. */
export const TEMPLATE_ENTRY_KINDS = [...TEMPLATE_RESOURCE_KINDS, "vault"] as const;
export const templateEntryKindSchema = z.enum(TEMPLATE_ENTRY_KINDS);
const templateMetadataSchema = z.record(z.string(), z.string()).superRefine((metadata, context) => {
  const entries = Object.entries(metadata);
  if (entries.length > 32) context.addIssue({ code: "custom", message: "Metadata holds at most 32 entries." });
  // eslint-disable-next-line no-control-regex
  const control = /[\u0000-\u001f\u007f]/;
  for (const [key, value] of entries) {
    const keyBytes = new TextEncoder().encode(key).length, valueBytes = new TextEncoder().encode(value).length;
    if (keyBytes < 1 || keyBytes > 64) context.addIssue({ code: "custom", path: [key], message: "A metadata key is 1 to 64 bytes." });
    if (valueBytes < 1 || valueBytes > 256) context.addIssue({ code: "custom", path: [key], message: "A metadata value is 1 to 256 bytes." });
    if (control.test(key) || control.test(value)) context.addIssue({ code: "custom", path: [key], message: "Metadata holds no control characters." });
    if (key.startsWith("lightspeed.")) context.addIssue({ code: "custom", path: [key], message: "The `lightspeed.` prefix is reserved." });
  }
});
const templateEntry = z.record(z.string(), z.unknown());
/** Text of at most `max` characters, counted as Unicode code points the way
 * the CLI and the configuration JSON Schema's `maxLength` count them, not as
 * the UTF-16 units of a JavaScript string's length. The exported schema
 * keeps the limit as `maxLength`, which counts code points too. */
function characters(max: number) {
  return z.string().min(1).refine(text => [...text].length <= max, `At most ${max} characters.`).meta({ maxLength: max });
}
const templateModelSchema = z.object({ providerId: id, apiKind: id, model: id }).strict();
const templateFilePathSchema = characters(MAX_TEMPLATE_PATH_LENGTH)
  .refine(path => normaliseTemplatePath(path) === path, "A path is relative, with no leading or trailing slash, empty segment, `.` or `..`, backslash or control character.");
/** Canonical standard base64 with padding: the bits a final symbol carries
 * past the last byte are zero, as every encoder writes them and as the CLI's
 * decoder requires. */
const base64Schema = z.string().regex(/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/][AQgw]==|[A-Za-z0-9+/]{2}[AEIMQUYcgkosw048]=)?$/, "Content is standard base64 with padding.");
const executableSchema = z.boolean().optional().describe("Whether the file is executable. Default false.");
const templateTextFileSchema = z.object({ path: templateFilePathSchema, content: z.string().refine(templateTextStorable, TEMPLATE_TEXT_NUL_MESSAGE).describe("The file's content, as UTF-8 text without a NUL character."), executable: executableSchema }).strict();
const templateBytesFileSchema = z.object({ path: templateFilePathSchema, contentBase64: base64Schema.describe("The file's content, base64 encoded."), executable: executableSchema }).strict();
/** Names the usual mistake when no form of a file matches: not exactly one
 * content field. Any other mismatch keeps zod's own message. */
function contentFieldsError(fields: readonly string[]) {
  return (issue: { code?: string; input?: unknown }) => {
    if (issue.code !== "invalid_union" || typeof issue.input !== "object" || issue.input === null) return undefined;
    const set = fields.filter(field => Object.hasOwn(issue.input as object, field));
    return set.length === 1 ? undefined : `A file sets exactly one of ${fields.join(", ")}.`;
  };
}
function checkFileSize(file: z.infer<typeof templateTextFileSchema> | z.infer<typeof templateBytesFileSchema>, context: z.RefinementCtx) {
  const bytes = templateFileBytes(file);
  if (bytes > MAX_TEMPLATE_FILE_BYTES) context.addIssue({ code: "custom", path: ["path"], message: `${file.path} is ${bytes} bytes; a file in a template is at most ${MAX_TEMPLATE_FILE_BYTES} bytes.` });
}
/** One file: UTF-8 text in `content`, or any bytes in `contentBase64`. */
export const templateDirectoryFileSchema = z.union([templateTextFileSchema, templateBytesFileSchema], { error: contentFieldsError(["content", "contentBase64"]) }).superRefine(checkFileSize);
/** A file a workspace declaration lists, at a path relative to the
 * workspace root: a file, or a directory whose files are listed with paths
 * relative to it. */
export const templateFileSchema = z.union([
  templateTextFileSchema,
  templateBytesFileSchema,
  z.object({
    path: templateFilePathSchema,
    directory: z.array(templateDirectoryFileSchema).max(MAX_TEMPLATE_FILES)
      .describe("Every file in the directory, with paths relative to it. The folders their paths imply are created."),
  }).strict(),
], { error: contentFieldsError(["content", "contentBase64", "directory"]) }).superRefine((file, context) => {
  if (!("directory" in file)) return checkFileSize(file, context);
  const paths = new Set<string>();
  for (const [index, inner] of file.directory.entries()) {
    if (paths.has(inner.path)) context.addIssue({ code: "custom", path: ["directory", index, "path"], message: `${file.path}/${inner.path} is listed twice.` });
    paths.add(inner.path);
  }
  for (const [index, inner] of file.directory.entries()) {
    const segments = inner.path.split("/");
    const folder = segments.slice(1).map((_, end) => segments.slice(0, end + 1).join("/")).find(ancestor => paths.has(ancestor));
    if (folder) context.addIssue({ code: "custom", path: ["directory", index, "path"], message: `${file.path}/${folder} is both a file and a folder.` });
  }
});
/** What happens to the contents of a workspace a template or universe
 * document declares. `managed`: the declared files are the whole workspace,
 * read-only, replaced at every apply, attached with `read` only, and deleted
 * when the declaration goes. `open`: the files only seed a workspace that is
 * missing; the universe owns what is written later, and the workspace is
 * released, not deleted, when the declaration goes. */
export const templateWorkspaceContentsSchema = z.enum(["managed", "open"]);
/** A committed snapshot's reference: `sha256:` and the lowercase hex SHA-256
 * of its manifest. */
export const snapshotRefSchema = z.string().regex(/^sha256:[0-9a-f]{64}$/, "A snapshot reference is `sha256:` and 64 lowercase hex digits.");
/** A workspace a template or universe document declares, owned whole while
 * it is installed: nobody else deletes or renames it. */
export const templateWorkspaceSchema = z.object({
  workspaceId: workspaceIdSchema,
  displayName: characters(100).optional().describe("The workspace's name, set at every apply."),
  contents: templateWorkspaceContentsSchema.optional()
    .describe("`managed`: `files` are the whole workspace, which is read-only, attached with `read` only, and deleted when the declaration goes. `open`: `files` seed a missing workspace once; later applies never touch its files, and it is released when the declaration goes. Default `open`."),
  files: z.array(templateFileSchema).max(MAX_TEMPLATE_FILES).optional()
    .describe("Files relative to the workspace root, each a file or a directory, given inline. No two overlap. With `managed` they are the whole workspace, and none means an empty one; with `open` they are the seed files."),
  snapshotRef: snapshotRefSchema.optional()
    .describe("The workspace's files as one committed VFS snapshot, in place of `files`: for a template, a snapshot in the template store; for a universe document, one in the universe itself. Uploaded before the put; a dry run accepts one not uploaded yet."),
}).strict().superRefine((workspace, context) => {
  if (workspace.files !== undefined && workspace.snapshotRef !== undefined) context.addIssue({ code: "custom", path: ["snapshotRef"], message: "A workspace gives its files inline in `files` or as `snapshotRef`, not both." });
  const files = workspace.files ?? [];
  for (const [index, file] of files.entries()) {
    const other = files.slice(0, index).find(earlier => pathsOverlap(earlier.path, file.path));
    if (other) context.addIssue({ code: "custom", path: ["files", index, "path"], message: other.path === file.path ? `${file.path} is listed twice.` : `${file.path} and ${other.path} overlap; a path cannot lie inside another.` });
  }
});
/** The resource sections a template and a universe document share, applied
 * by the same engine. */
const templateResourceSections = {
  credentials: z.array(templateEntry).optional().describe("Token credentials, as a universe document's `credentials` entries, never with a secret."),
  modelDefaults: z.object({ agentRun: templateModelSchema.optional(), speechToText: templateModelSchema.optional() }).strict().optional()
    .describe("The universe's model defaults, by slot."),
  mcpServers: z.array(templateEntry).optional().describe("MCP servers, as a universe document's `mcpServers` entries."),
  profiles: z.array(templateEntry).optional().describe("Profiles, as a universe document's `profiles` entries, with includes already inlined."),
  workspaces: z.array(templateWorkspaceSchema).optional()
    .describe("Workspaces, owned whole, with their files inline or as a snapshot."),
};
function checkWorkspaces(owner: "template" | "document") {
  return (content: { workspaces?: TemplateWorkspace[] | undefined }, context: z.RefinementCtx) => {
    const workspaces = content.workspaces ?? [];
    const seen = new Set<string>();
    for (const [index, workspace] of workspaces.entries()) {
      if (seen.has(workspace.workspaceId)) context.addIssue({ code: "custom", path: ["workspaces", index, "workspaceId"], message: `The workspace ${workspace.workspaceId} is declared twice.` });
      seen.add(workspace.workspaceId);
    }
    const files = workspaces.reduce((sum, workspace) => sum + (workspace.files ?? []).reduce((count, file) => count + templateFileCount(file), 0), 0);
    if (files > MAX_TEMPLATE_FILES) context.addIssue({ code: "custom", path: ["workspaces"], message: `The ${owner} holds ${files} files; a ${owner} holds at most ${MAX_TEMPLATE_FILES}.` });
  };
}
/** A template's content: the universe document's sections, in its entry
 * shapes, without secret values. The backend checks each entry against the
 * public API's input type. */
export const templateContentSchema = z.object({
  displayName: name.optional(),
  // Kept as sent, never trimmed: a document compares its text with what it
  // reads back, so a changed value would differ on every diff. A YAML block
  // scalar's trailing newline is therefore kept.
  description: characters(2000).refine(text => text.trim().length > 0, "A description is not blank.").optional(),
  tags: z.array(characters(32).refine(tag => tag.trim() === tag, "A tag has no surrounding whitespace.")).max(MAX_TEMPLATE_TAGS)
    .refine(tags => new Set(tags).size === tags.length, "Each tag is listed once.").optional()
    .describe("Free labels for grouping and filtering; the Platform gives them no meaning."),
  metadata: templateMetadataSchema.optional().describe("Facts about the template that something displays or reads, with the rules of a universe's metadata."),
  ...templateResourceSections,
  vaults: z.array(id).max(MAX_SHARED_UNIVERSE_VAULTS).refine(vaults => new Set(vaults).size === vaults.length, "Each vault is listed once.").optional()
    .describe("Shared vaults, by handle or id, that the template attaches while it is installed, where a rule of the vault offers or requires it for the universe. A starter copy makes them the universe's own choices."),
}).strict().superRefine(checkWorkspaces("template"));
/** The sections of a universe document that the Platform manages as an
 * install bound to that universe: credentials without values, model
 * defaults, MCP servers, workspaces and their files, and profiles, in the
 * template's shapes and limits. A section left out is not managed by the
 * document; an empty list removes every entry it managed there. */
export const universeDocumentContentSchema = z.object(templateResourceSections).strict().superRefine(checkWorkspaces("document"));
/** The steps of a staged document apply. `credentials` writes only the
 * credentials and removes nothing, so that what the rest refers to exists
 * first; `rest` writes the other sections, then removes dropped entries of
 * every kind and releases the sections left out. */
export const universeDocumentStageSchema = z.enum(["credentials", "rest"]);
/** Who manages a resource in a universe: an installed template, or the
 * universe's own document. */
export const templateOwnerSchema = z.enum(["template", "document"]);
export const templateRuleInputSchema = z.object({
  ...distributionRule,
  takeOver: z.boolean().optional().describe("Replace a resource that already holds one of the template's ids and that no template owns. Only with mode required, and never with starter. Default false."),
  starter: z.boolean().optional().describe("Hand the template out as a copy instead of installing it: the ids that are free are created once, nothing is managed afterwards, and later template changes do not arrive. A required rule copies once per universe; an offered one when the Owner adds it. Default false."),
}).strict().superRefine((rule, context) => {
  checkScope(rule, context);
  if (rule.takeOver && rule.mode !== "required") context.addIssue({ code: "custom", path: ["takeOver"], message: "Only a required rule takes over; an Owner chooses takeover when linking an offered template." });
  if (rule.starter && rule.takeOver) context.addIssue({ code: "custom", path: ["starter"], message: "A starter rule never takes over." });
});
export const templateRuleViewSchema = z.object({
  scope: vaultRuleScopeSchema, organizationId: id.nullable(), organizationHandle: z.string().nullable(),
  mode: vaultRuleModeSchema, takeOver: z.boolean(), starter: z.boolean(),
});
/** Where a link stands. `pending` waits for an apply; `applied` and
 * `incomplete` are installs whose last apply wrote every entry or not;
 * `copied` is a starter copy that was made and is not applied again unless
 * the Owner adds it again; `removing` is an uninstall whose resources are
 * still being removed. */
export const templateLinkStatusSchema = z.enum(["pending", "applied", "incomplete", "copied", "removing"]);
/** What one apply did with one entry. */
export const templateEntryOutcomeSchema = z.object({
  kind: templateEntryKindSchema,
  resourceId: z.string(),
  outcome: z.enum(["created", "updated", "unchanged", "takenOver", "skipped", "failed", "removed", "released", "present"])
    .describe("`removed`: a resource the template no longer declares, or that an uninstall ends, was removed. `released`: an open workspace the template no longer declares, or that an uninstall ends, stays as an ordinary workspace and is no longer owned. `present`: a starter copy found the id taken and left it alone, which is not a failure."),
  heldByTemplate: z.string().nullable().optional().describe("For a skipped entry: the handle of the template that owns the id, or null when a resource no template owns holds it."),
  message: z.string().optional().describe("Why an entry was skipped or failed, or that a resource changed outside the Platform was replaced."),
});
export const templateApplyReportSchema = z.object({
  hash: z.string().describe("The content hash this apply wrote."),
  startedAt: timestamp, finishedAt: timestamp,
  entries: z.array(templateEntryOutcomeSchema),
  error: z.string().optional().describe("A failure that stopped the apply before its entries, such as the runtime being unreachable."),
});
export const templateLinkViewSchema = z.object({
  universeId: id.describe("Platform universe id"), universeHandle: z.string(), organizationId: id,
  templateId: id, templateHandle: z.string(),
  mode: vaultRuleModeSchema.describe("Required by a rule, or chosen by the universe from an offered template."),
  takeOver: z.boolean(),
  starter: z.boolean().describe("Whether the winning rule hands the template out as a copy rather than installing it."),
  status: templateLinkStatusSchema,
  upToDate: z.boolean().describe("Whether the last apply wrote the template's current content. A copy keeps the content it was made from."),
  appliedAt: timestamp.nullable(), nextAttemptAt: timestamp.nullable(), attempts: z.number().int(),
  report: templateApplyReportSchema.nullable(),
});
export const templateSummarySchema = z.object({
  id, handle: z.string(), displayName: z.string().nullable(), description: z.string().nullable(),
  tags: z.array(z.string()), metadata: z.record(z.string(), z.string()),
  contentHash: z.string(),
  entryCount: z.number().int().describe("Entries across all sections: each model default slot and each workspace counts as one; vaults do not."),
  rules: z.array(templateRuleViewSchema),
  linkCount: z.number().int(), pendingCount: z.number().int(), incompleteCount: z.number().int(),
  updatedBy: z.string().nullable().describe("Who last changed the template: a person's or service user's name, or the name of the process that did."), updatedAt: timestamp,
});
export const templateViewSchema = templateSummarySchema.extend({ content: templateContentSchema });
/** What a change would do in one universe. Entry actions and dependents are given only for a dry run. */
export const templatePlanSchema = z.object({
  universeId: id.describe("Platform universe id"), handle: z.string(), organizationId: id,
  templateId: id.nullable().describe("Null when the template does not exist yet."), templateHandle: z.string(),
  link: z.enum(["added", "removed", "kept", "copied", "unlinked"])
    .describe("`added` and `kept`: the template is installed. `copied`: a starter copy is made or kept. `removed`: the template is uninstalled and what it manages is removed. `unlinked`: the link ends and its resources stay as local copies."),
  entries: z.array(z.object({
    kind: templateEntryKindSchema, resourceId: z.string(),
    action: z.enum(["create", "update", "unchanged", "takeOver", "skip", "remove", "release", "present", "attach"])
      .describe("`remove`: a managed resource is removed. `release`: an open workspace stays as an ordinary workspace and is no longer owned. `present`: a starter copy leaves a taken id alone. `attach`: a shared vault the template lists is attached; one the universe does not get (no rule gives it, no vault has the handle, or the limit is reached) is `skip`, with `message` saying which."),
    heldByTemplate: z.string().nullable().optional(),
    message: z.string().optional().describe("For a skipped vault: why the universe does not get it."),
  })),
  dependents: z.array(z.object({
    kind: templateResourceKindSchema, resourceId: z.string(),
    dependsOn: z.object({ kind: templateResourceKindSchema, resourceId: z.string() }),
  })).describe("Local resources that use something this change removes and stop working with it: MCP servers that use a removed credential, and profiles that attach a removed server or workspace or name a removed profile as a subagent. The removal goes ahead."),
  missingVaults: z.array(z.string()).describe("Shared vaults an entry refers to that the universe will not have after the change: neither the template's vaults nor the universe's provide them."),
  error: z.string().optional().describe("Why the universe's current state could not be read for the plan."),
});
export const universeTemplateEntrySchema = z.object({
  templateId: id, handle: z.string(), displayName: z.string().nullable(), description: z.string().nullable(),
  tags: z.array(z.string()), metadata: z.record(z.string(), z.string()),
  mode: vaultRuleModeSchema, scope: vaultRuleScopeSchema,
  linked: z.boolean().describe("Required templates are always linked; an offered one when the universe chose it."),
  takeOver: z.boolean(),
  starter: z.boolean().describe("How the template comes into this universe, from the winning rule: as a copy (starter) or installed and managed."),
  entries: z.array(z.object({ kind: templateEntryKindSchema, resourceId: z.string() }))
    .describe("What the template declares, in apply order: each credential, model default slot, MCP server, workspace and profile, then each shared vault it lists, by handle or id."),
  link: templateLinkViewSchema.nullable(),
});
export const templateOwnedResourceSchema = z.object({
  kind: templateResourceKindSchema, resourceId: z.string(),
  contents: templateWorkspaceContentsSchema.optional().describe("For a workspace: whether its contents are managed or open."),
  owner: templateOwnerSchema.describe("`template`: an installed template manages the resource. `document`: the universe document does; the template fields then name its internal install, which is shown as \"the universe document\"."),
  templateId: id, templateHandle: z.string(), templateDisplayName: z.string().nullable(),
});
/** A universe's stored document: the sections the Platform manages for it. */
export const universeDocumentViewSchema = z.object({
  content: universeDocumentContentSchema,
  starter: z.boolean().describe("Whether the document is a starter: copied once, creating only what is missing, and managing nothing afterwards."),
  contentHash: z.string(),
  updatedAt: timestamp,
});
export type TemplateContent = z.infer<typeof templateContentSchema>;
export type TemplateDirectoryFile = z.infer<typeof templateDirectoryFileSchema>;
export type TemplateFile = z.infer<typeof templateFileSchema>;
export type TemplateWorkspace = z.infer<typeof templateWorkspaceSchema>;
export type TemplateWorkspaceContents = z.infer<typeof templateWorkspaceContentsSchema>;
export type TemplateEntryKind = z.infer<typeof templateEntryKindSchema>;
export type TemplateLinkStatus = z.infer<typeof templateLinkStatusSchema>;
export type TemplateRuleInput = z.infer<typeof templateRuleInputSchema>;
export type TemplateRuleView = z.infer<typeof templateRuleViewSchema>;
export type TemplateResourceKind = z.infer<typeof templateResourceKindSchema>;
export type TemplateEntryOutcome = z.infer<typeof templateEntryOutcomeSchema>;
export type TemplateApplyReport = z.infer<typeof templateApplyReportSchema>;
export type TemplateLinkView = z.infer<typeof templateLinkViewSchema>;
export type TemplateSummary = z.infer<typeof templateSummarySchema>;
export type TemplateView = z.infer<typeof templateViewSchema>;
export type TemplatePlan = z.infer<typeof templatePlanSchema>;
export type UniverseTemplateEntry = z.infer<typeof universeTemplateEntrySchema>;
export type TemplateOwnedResource = z.infer<typeof templateOwnedResourceSchema>;
export type TemplateOwner = z.infer<typeof templateOwnerSchema>;
export type UniverseDocumentContent = z.infer<typeof universeDocumentContentSchema>;
export type UniverseDocumentStage = z.infer<typeof universeDocumentStageSchema>;
export type UniverseDocumentView = z.infer<typeof universeDocumentViewSchema>;
const templatePath = { template: id.describe("Template id or handle") };
const vaultPath = { vault: id.describe("Shared vault id or handle") };
const dryRun = z.boolean().optional().describe("Compute the result and the universes it would change without writing anything.");
const unlink = z.boolean().optional().describe("Unlink the links this change ends instead of uninstalling them: their resources stay as local, editable copies and the vaults the template attached become the universes' own choices. Default false: what the template manages is removed.");
const ok = z.object({ ok: z.literal(true) });
const organizationPath = { organizationId: id };
const universePath = { universe: id };

/** Platform owns identity schemas; the shared runtime catalog remains Rust-owned.
 * Every native client and route generator reads this one descriptor collection. */
export const PLATFORM_OPERATIONS = {
  ...SESSION_OPERATIONS,
  ...CREDENTIAL_OPERATIONS,
  ...OAUTH_APP_OPERATIONS,
  ...USER_OPERATIONS,
  "platform/settings/list": { helper: { name: "listPlatformSettings" }, method: "GET", path: "/api/v1/platform/settings", params: z.object({}).strict(), result: z.object({ settings: z.array(platformSettingViewSchema) }) },
  "platform/settings/put": { helper: { name: "putPlatformSetting" }, method: "PUT", path: "/api/v1/platform/settings/{key}", params: platformSettingPutSchema, result: z.object({ setting: platformSettingViewSchema }) },
  "platform/organizations/list": { helper: { name: "listOrganizations" }, method: "GET", path: "/api/v1/platform/organizations", params: z.object({}).strict(), result: z.object({ organizations: z.array(z.union([organizationViewSchema, organizationReferenceSchema])).describe("The organizations the caller holds a role in, or administers. A deployment workload that manages providers, vaults, templates or memberships gets every shared organization as its id, handle and name only."), canCreate: z.boolean() }) },
  "platform/organizations/enroll": { helper: { name: "enrollOrganization" }, method: "POST", path: "/api/v1/organizations/enroll",
    params: organizationCreateSchema.pick({ handle: true, name: true }),
    result: z.object({ organizationId: id, enrolled: z.boolean().describe("True when this request created the organization; false when the workload already belongs to it.") }) },
  "platform/organizations/create": { helper: { name: "createOrganization" }, method: "POST", path: "/api/v1/platform/organizations", params: organizationCreateSchema, result: z.object({ organization: organizationViewSchema }) },
  "platform/organizations/ensure-personal": {
    helper: { name: "ensurePersonalOrganization" }, method: "PUT", path: "/api/v1/platform/organizations/personal",
    params: z.strictObject({
      handle: handle.describe("Handle for a new personal organization. An existing personal organization keeps its handle."),
      personal: personalOwner,
      dryRun: z.boolean().optional().describe("Preview without creating a user, organization or membership."),
    }),
    result: z.object({
      organizationId: id.nullable().describe("Null only when previewing a new organization."),
      handle: id.describe("The organization's actual handle, which may differ from the requested handle."),
      created: z.boolean().describe("Whether this call created the organization or would create it in a dry run."),
    }),
  },
  "platform/organizations/read": { helper: { name: "readOrganization" }, method: "GET", path: "/api/v1/platform/organizations/{organizationId}", params: z.object(organizationPath).strict(), result: z.object({ organization: organizationViewSchema }) },
  "platform/organizations/update": { helper: { name: "updateOrganization" }, method: "PATCH", path: "/api/v1/platform/organizations/{organizationId}", params: organizationUpdateSchema.extend(organizationPath), result: z.object({ organization: organizationViewSchema }) },
  "platform/organizations/members/list": { helper: { name: "listOrganizationMembers" }, method: "GET", path: "/api/v1/platform/organizations/{organizationId}/members", params: z.object(organizationPath).strict(), result: z.object({ members: z.array(organizationMemberViewSchema) }) },
  "platform/organizations/members/put": { helper: { name: "putOrganizationMember" }, method: "PUT", path: "/api/v1/platform/organizations/{organizationId}/members/{userId}", params: organizationMemberPutSchema.extend(organizationPath), result: z.object({ member: organizationMemberViewSchema }) },
  "platform/organizations/members/delete": { helper: { name: "removeOrganizationMember" }, method: "DELETE", path: "/api/v1/platform/organizations/{organizationId}/members/{userId}", params: z.object({ ...organizationPath, userId: id }).strict(), result: ok },
  "platform/organizations/service-users/list": { helper: { name: "listServiceUsers" }, method: "GET", path: "/api/v1/platform/organizations/{organizationId}/service-users", params: z.object(organizationPath).strict(), result: z.object({ serviceUsers: z.array(serviceUserViewSchema) }) },
  "platform/organizations/service-users/create": { helper: { name: "createServiceUser" }, method: "POST", path: "/api/v1/platform/organizations/{organizationId}/service-users", params: serviceUserCreateSchema.extend(organizationPath), result: z.object({ serviceUser: serviceUserViewSchema }) },
  "platform/organizations/service-users/update": { helper: { name: "updateServiceUser" }, method: "PATCH", path: "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}", params: serviceUserUpdateSchema.extend({ ...organizationPath, serviceUserId: id }), result: z.object({ serviceUser: serviceUserViewSchema }) },
  "platform/service-users/federated-credentials/list": { helper: { name: "listFederatedCredentials" }, method: "GET", path: federatedPath, params: z.object(federationOwner).strict(), result: z.object({ credentials: z.array(federatedCredentialView), issuers: z.array(id) }) },
  "platform/service-users/federated-credentials/put": { helper: { name: "putFederatedCredential" }, method: "PUT", path: federatedPath, params: federatedIdentity.extend({ ...federationOwner, createOnly: z.boolean().optional() }), result: z.object({ credential: federatedCredentialView }) },
  "platform/service-users/federated-credentials/delete": { helper: { name: "deleteFederatedCredential" }, method: "DELETE", path: federatedPath + "/{credentialId}", params: z.object({ ...federationOwner, credentialId: z.uuid() }).strict(), result: ok },
  "platform/universes/adopt": { helper: { name: "adoptUniverse" }, method: "POST", path: "/api/v1/platform/organizations/{organizationId}/universes/adopt", params: organizationUniverseAdoptSchema.extend(organizationPath), result: z.object({ universe: platformUniverseViewSchema }) },
  "platform/universes/create": { helper: { name: "createUniverse" }, method: "POST", path: "/api/v1/platform/organizations/{organizationId}/universes", params: organizationUniverseCreateSchema.extend(organizationPath), result: z.object({ universe: platformUniverseViewSchema }) },
  "platform/universes/update": { helper: { name: "updateUniverse" }, method: "PATCH", path: "/api/v1/platform/universes/{universe}", params: universeLifecycleUpdateSchema.extend(universePath), result: z.object({ universe: platformUniverseViewSchema }) },
  "platform/universes/grants/list": { helper: { name: "listUniverseGrants" }, method: "GET", path: "/api/v1/platform/universes/{universe}/grants", params: z.object(universePath).strict(), result: z.object({ grants: z.array(universeGrantViewSchema) }) },
  "platform/universes/grants/put": { helper: { name: "putUniverseGrant" }, method: "PUT", path: "/api/v1/platform/universes/{universe}/grants", params: universeGrantPutSchema.extend(universePath), result: z.object({ grant: universeGrantViewSchema }) },
  "platform/universes/grants/delete": { helper: { name: "removeUniverseGrant" }, method: "DELETE", path: "/api/v1/platform/universes/{universe}/grants/{grantId}", params: z.object({ ...universePath, grantId: id }).strict(), result: ok },
  "platform/universes/read": { helper: { name: "readPlatformUniverse" }, method: "GET", path: "/api/v1/platform/universes/{universe}", params: z.object(universePath).strict(), result: z.object({ universe: platformUniverseViewSchema }) },
  "platform/universes/access-policy/read": { helper: { name: "readUniverseAccessPolicy" }, method: "GET", path: "/api/v1/platform/universes/{universe}/access-policy", params: z.object(universePath).strict(), result: z.object({ policy: universeAccessPolicySchema }) },
  "platform/universes/access-policy/put": { helper: { name: "putUniverseAccessPolicy" }, method: "PUT", path: "/api/v1/platform/universes/{universe}/access-policy", params: z.object({ ...universePath, policy: universeAccessPolicySchema }).strict(), result: z.object({ policy: universeAccessPolicySchema }) },
  "platform/environment-providers/rules/list": { helper: { name: "listEnvironmentProviderRules" }, method: "GET", path: "/api/v1/platform/environment-provider-rules",
    params: z.object({}).strict(), result: z.object({ rules: z.array(environmentProviderRuleViewSchema), universes: z.array(z.object({ universeId: id, handle: z.string(), providerIds: z.array(id), sync: providerSyncStatusSchema })) }) },
  "platform/environment-providers/rules/read": { helper: { name: "readEnvironmentProviderRules" }, method: "GET", path: "/api/v1/platform/environment-providers/{providerId}/rules",
    params: z.object({ providerId: id }).strict(), result: z.object(providerRules) },
  "platform/environment-providers/rules/put": { helper: { name: "putEnvironmentProviderRules" }, method: "PUT", path: "/api/v1/platform/environment-providers/{providerId}/rules",
    params: z.object({ providerId: id, rules: z.array(environmentProviderRuleInputSchema).max(50), dryRun }).strict(),
    result: z.object({ ...providerRules, changes: z.array(universeEnvironmentProviderChangeSchema) }) },
  "platform/universes/environment-providers/read": { helper: { name: "readUniverseEnvironmentProviderChoices" }, method: "GET", path: "/api/v1/platform/universes/{universe}/environment-providers",
    params: z.object(universePath).strict(), result: z.object(providerChoices) },
  "platform/universes/environment-providers/put": { helper: { name: "putUniverseEnvironmentProviderChoices" }, method: "PUT", path: "/api/v1/platform/universes/{universe}/environment-providers",
    params: z.object({ ...universePath, providerIds: z.array(id).refine(ids => new Set(ids).size === ids.length, "Each provider is listed once.").describe("The offered providers chosen by this universe's Owner."), dryRun }).strict(),
    result: z.object({ ...providerChoices, changes: z.array(universeEnvironmentProviderChangeSchema) }) },
  "platform/vaults/rules/list": { helper: { name: "listVaultRules" }, method: "GET", path: "/api/v1/platform/vault-rules", params: z.object({}).strict(), result: z.object({ rules: z.array(vaultRuleViewSchema) }) },
  "platform/vaults/rules/read": { helper: { name: "readVaultRules" }, method: "GET", path: "/api/v1/platform/vaults/{vault}/rules", params: z.object(vaultPath).strict(), result: z.object({ vaultId: id, rules: z.array(vaultRuleViewSchema) }) },
  "platform/vaults/rules/put": { helper: { name: "putVaultRules" }, method: "PUT", path: "/api/v1/platform/vaults/{vault}/rules",
    params: z.object({ ...vaultPath, rules: z.array(vaultRuleInputSchema).max(50).describe("Every rule of the vault; an empty list removes them all."), dryRun }).strict(),
    result: z.object({ vaultId: id, rules: z.array(vaultRuleViewSchema), changes: z.array(universeVaultChangeSchema).describe("The universes whose shared vaults change.") }) },
  "platform/universes/vaults/read": { helper: { name: "readUniverseVaultChoices" }, method: "GET", path: "/api/v1/platform/universes/{universe}/vaults", params: z.object(universePath).strict(),
    result: z.object({ vaults: z.array(universeVaultEntrySchema).describe("Attached vaults in lookup order, then offered vaults not chosen, by handle.") }) },
  "platform/universes/vaults/put": { helper: { name: "putUniverseVaultChoices" }, method: "PUT", path: "/api/v1/platform/universes/{universe}/vaults",
    params: z.object({
      ...universePath,
      vaults: z.array(id).max(MAX_SHARED_UNIVERSE_VAULTS).refine(vaults => new Set(vaults).size === vaults.length, "Each vault is listed once.")
        .describe("The chosen offered vaults, by id or handle, in lookup order."),
      dryRun,
    }).strict(),
    result: z.object({ vaults: z.array(universeVaultEntrySchema), changes: z.array(universeVaultChangeSchema).describe("The universes whose shared vaults change.") }) },
  "platform/templates/list": { helper: { name: "listTemplates" }, method: "GET", path: "/api/v1/platform/templates",
    params: z.object({ tag: z.string().min(1).optional().describe("Only templates with this tag.") }).strict(),
    result: z.object({ templates: z.array(templateSummarySchema) }) },
  "platform/templates/read": { helper: { name: "readTemplate" }, method: "GET", path: "/api/v1/platform/templates/{template}",
    params: z.object(templatePath).strict(),
    result: z.object({
      template: templateViewSchema.describe("The template. A Platform Admin sees every rule; anyone else sees only the rules that reach a universe they can see, and no `updatedBy`."),
      links: z.array(templateLinkViewSchema).describe("Every link of the template; given to Platform Admins only, empty otherwise."),
    }) },
  "platform/templates/put": { helper: { name: "putTemplate" }, method: "PUT", path: "/api/v1/platform/templates/{template}",
    params: z.object({
      ...templatePath,
      content: templateContentSchema.optional().describe("The complete document; replaces the stored one. Required to create a template."),
      rules: z.array(templateRuleInputSchema).max(MAX_TEMPLATE_RULES).optional().describe("Every rule of the template; an empty list removes them all. Left out, the rules are kept. A rule switched to starter unlinks the installs it reaches; one switched from starter installs over the earlier copies."),
      unlink,
      dryRun,
    }).strict(),
    result: z.object({
      template: templateViewSchema.nullable().describe("The template as stored; for a dry run that creates, null."),
      created: z.boolean(),
      changes: z.array(templatePlanSchema).describe("The universes the change reaches: links added, kept, copied, uninstalled or unlinked, and for a dry run what each entry would do, removals included, and what depends on them."),
      truncated: z.boolean().describe("Whether `changes` was cut short; `universeCount` gives the full number."),
      universeCount: z.number().int(),
    }) },
  "platform/templates/delete": { helper: { name: "deleteTemplate" }, method: "DELETE", path: "/api/v1/platform/templates/{template}",
    params: z.object({ ...templatePath, unlink, dryRun }).strict(),
    result: z.object({ changes: z.array(templatePlanSchema).describe("The links that end. Each install is uninstalled: what the template manages is removed in the background, and the template's handle is free at once. With `unlink`, the resources stay as local copies instead. Starter copies are local already and stay.") }) },
  "platform/templates/apply": { helper: { name: "applyTemplate" }, method: "POST", path: "/api/v1/platform/templates/{template}/apply",
    params: z.object(templatePath).strict(),
    result: z.object({ links: z.number().int().describe("Installs set to be applied again. Starter copies are not copied again.") }) },
  "platform/universes/templates/read": { helper: { name: "readUniverseTemplates" }, method: "GET", path: "/api/v1/platform/universes/{universe}/templates",
    params: z.object(universePath).strict(),
    result: z.object({
      templates: z.array(universeTemplateEntrySchema).describe("Required templates, then offered ones, by handle."),
      resources: z.array(templateOwnedResourceSchema).describe("The resources in the universe that an installed template manages; they cannot be changed in the universe."),
    }) },
  "platform/universes/templates/put": { helper: { name: "putUniverseTemplates" }, method: "PUT", path: "/api/v1/platform/universes/{universe}/templates",
    params: z.object({
      ...universePath,
      templates: z.array(z.object({ template: id.describe("Template id or handle"), takeOver: z.boolean().optional() }).strict()).max(MAX_UNIVERSE_TEMPLATES)
        .refine(templates => new Set(templates.map(entry => entry.template)).size === templates.length, "Each template is listed once.")
        .describe("Every offered template the universe installs or adds as a copy. Required templates are linked anyway and are not listed. An offered template left out is uninstalled: what it manages is removed."),
      unlink: z.array(id.describe("Template id or handle")).max(MAX_UNIVERSE_TEMPLATES)
        .refine(templates => new Set(templates).size === templates.length, "Each template is listed once.").optional()
        .describe("Templates the universe chose that `templates` leaves out and that are unlinked instead of uninstalled: their resources stay as local, editable copies. Each must be chosen now and not listed in `templates`."),
      dryRun,
    }).strict().superRefine((params, context) => {
      const kept = new Set(params.templates.map(entry => entry.template));
      for (const [index, template] of (params.unlink ?? []).entries()) {
        if (kept.has(template)) context.addIssue({ code: "custom", path: ["unlink", index], message: `${template} is both kept and unlinked.` });
      }
    }),
    result: z.object({ templates: z.array(universeTemplateEntrySchema), changes: z.array(templatePlanSchema) }) },
  "platform/universes/templates/apply": { helper: { name: "applyUniverseTemplates" }, method: "POST", path: "/api/v1/platform/universes/{universe}/templates/apply",
    params: z.object({ ...universePath, template: id.optional().describe("Apply only this linked template; left out, every link. A starter that was copied is copied again, which creates only what is missing.") }).strict(),
    result: z.object({ templates: z.array(universeTemplateEntrySchema) }) },
  "platform/universes/document/read": { helper: { name: "readUniverseDocument" }, method: "GET", path: "/api/v1/platform/universes/{universe}/document",
    params: z.object(universePath).strict(),
    result: z.object({
      document: universeDocumentViewSchema.nullable().describe("The stored document, or null when the universe has none."),
      link: templateLinkViewSchema.nullable().describe("The document's install: its status and last report."),
    }) },
  "platform/universes/document/put": { helper: { name: "putUniverseDocument" }, method: "PUT", path: "/api/v1/platform/universes/{universe}/document",
    params: z.object({
      ...universePath,
      content: universeDocumentContentSchema.describe("The document's managed sections; replaces the stored ones. A section left out is released: its resources stay and are no longer managed."),
      starter: z.boolean().optional().describe("Copy the document once instead of managing it: what is missing is created and nothing is locked. Applying again creates only what is still missing. Default false."),
      stage: universeDocumentStageSchema.optional().describe("Apply only this step: `credentials` writes the credentials and removes nothing; `rest` writes the other sections, then removes dropped entries and releases sections left out. Left out, the whole document is applied."),
      dryRun,
    }).strict(),
    result: z.object({
      plan: templatePlanSchema.describe("What the apply does in the universe, entry by entry, with removals and their dependents."),
      link: templateLinkViewSchema.nullable().describe("The document's install after the apply, with its report; for a dry run, the install as it stands, or null when there is none."),
    }) },
  "platform/universes/document/delete": { helper: { name: "deleteUniverseDocument" }, method: "DELETE", path: "/api/v1/platform/universes/{universe}/document",
    params: z.object({
      ...universePath,
      unlink: z.boolean().optional().describe("End the install and keep its resources as local, editable copies. Default false: what the document manages is removed in the background."),
      dryRun,
    }).strict(),
    result: z.object({ plan: templatePlanSchema.describe("What ending the install does: `removed` when it uninstalls, `unlinked` when it keeps the resources. A universe without a document is not found.") }) },
} as const;
export type PlatformOperationId = keyof typeof PLATFORM_OPERATIONS;
export type PlatformOperationParams<K extends PlatformOperationId> = z.input<typeof PLATFORM_OPERATIONS[K]["params"]>;
export type PlatformOperationResult<K extends PlatformOperationId> = z.infer<typeof PLATFORM_OPERATIONS[K]["result"]>;
