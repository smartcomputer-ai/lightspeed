import { z } from "zod";

/// "Sign in with Lightspeed": an app an organization registers so people
/// sign in to it with their Lightspeed account and it calls the API as them.
const redirectUris = z.array(z.string().url().max(2000)).min(1).max(20)
  .describe("Where the Platform may send authorization codes, compared exactly. https, or http on localhost for development.");
export const oauthAppUniversesSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("selected"), universeIds: z.array(z.uuid()).max(1000).describe("Runtime universe ids in the organization.") }).strict(),
  z.object({ kind: z.literal("organization").describe("Every universe in the organization, including ones created later.") }).strict(),
]).describe("The universes the app's tokens can reach. Inside them, the signed-in person's own current access applies.");
const tokenEndpointAuthMethod = z.enum(["client_secret_basic", "client_secret_post"])
  .describe("How the app presents its secret at the token endpoint. Default client_secret_basic.");
export const oauthAppCreateSchema = z.object({
  name: z.string().trim().min(1).max(120),
  redirectUris,
  universes: oauthAppUniversesSchema,
  tokenEndpointAuthMethod: tokenEndpointAuthMethod.optional(),
}).strict();
export const oauthAppUpdateSchema = z.object({
  name: z.string().trim().min(1).max(120).optional(),
  redirectUris: redirectUris.optional(),
  universes: oauthAppUniversesSchema.optional(),
  tokenEndpointAuthMethod: tokenEndpointAuthMethod.optional(),
  enabled: z.boolean().optional().describe("Disabling revokes every token the app holds."),
}).strict().describe("Reaching more universes, or adding a redirect URI, revokes the app's tokens: people authorize it again on their next sign-in.");
export const oauthAppViewSchema = z.object({
  handle: z.string().optional().describe("Stable organization-local handle for a declaratively provisioned app."),
  clientId: z.string(), name: z.string(), organizationId: z.string(),
  redirectUris: z.array(z.string()), enabled: z.boolean(),
  universes: oauthAppUniversesSchema,
  tokenEndpointAuthMethod,
  createdBy: z.string(), createdAt: z.string().datetime(), updatedAt: z.string().datetime(),
});
const oauthAppPutSchema = oauthAppCreateSchema.extend({
  organizationId: z.string().min(1),
  handle: z.string().max(63).regex(/^[a-z0-9]+(?:-[a-z0-9]+)*$/),
  clientSecret: z.string().regex(/^lsc_[A-Za-z0-9_-]{32,128}$/).describe("App secret from the installer's secret store, with lsc_ followed by 32 to 128 base64url characters."),
  enabled: z.boolean().optional(),
  dryRun: z.boolean().optional(),
});
export type OAuthAppPut = z.infer<typeof oauthAppPutSchema>;
export type OAuthAppCreate = z.infer<typeof oauthAppCreateSchema>;
export type OAuthAppUpdate = z.infer<typeof oauthAppUpdateSchema>;
export type OAuthAppView = z.infer<typeof oauthAppViewSchema>;

const appPath = { organizationId: z.string().min(1), clientId: z.string().min(1).max(200) };
const withSecret = z.object({ app: oauthAppViewSchema, clientSecret: z.string().describe("Shown once. Store it in the app's secret store.") });
export const OAUTH_APP_OPERATIONS = {
  "platform/organizations/apps/put": { helper: { name: "putOrganizationApp" }, method: "PUT", path: "/api/v1/platform/organizations/{organizationId}/apps/by-handle/{handle}", params: oauthAppPutSchema,
    result: z.object({ clientId: z.string().nullable().describe("Null when previewing a new registration."), action: z.enum(["create", "update", "unchanged"]), updated: z.array(z.string()), secretReplaced: z.boolean() }) },
  "platform/organizations/apps/list": { helper: { name: "listOrganizationApps" }, method: "GET", path: "/api/v1/platform/organizations/{organizationId}/apps", params: z.object({ organizationId: appPath.organizationId }).strict(), result: z.object({ apps: z.array(oauthAppViewSchema) }) },
  "platform/organizations/apps/create": { helper: { name: "createOrganizationApp" }, method: "POST", path: "/api/v1/platform/organizations/{organizationId}/apps", params: oauthAppCreateSchema.extend({ organizationId: appPath.organizationId }), result: withSecret },
  "platform/organizations/apps/read": { helper: { name: "readOrganizationApp" }, method: "GET", path: "/api/v1/platform/organizations/{organizationId}/apps/{clientId}", params: z.object(appPath).strict(), result: z.object({ app: oauthAppViewSchema }) },
  "platform/organizations/apps/update": { helper: { name: "updateOrganizationApp" }, method: "PATCH", path: "/api/v1/platform/organizations/{organizationId}/apps/{clientId}", params: oauthAppUpdateSchema.extend(appPath), result: z.object({ app: oauthAppViewSchema }) },
  "platform/organizations/apps/rotate-secret": { helper: { name: "rotateOrganizationAppSecret" }, method: "POST", path: "/api/v1/platform/organizations/{organizationId}/apps/{clientId}/rotate-secret", params: z.object(appPath).strict(), result: withSecret },
  "platform/organizations/apps/delete": { helper: { name: "deleteOrganizationApp" }, method: "DELETE", path: "/api/v1/platform/organizations/{organizationId}/apps/{clientId}", params: z.object(appPath).strict(), result: z.object({ deleted: z.literal(true) }) },
} as const;
