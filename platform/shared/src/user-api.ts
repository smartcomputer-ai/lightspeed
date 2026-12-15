import { z } from "zod";

const id = z.string().min(1).max(1024).regex(/^[^\0]+$/);
const externalId = id.describe("Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.");
const identity = z.strictObject({ issuer: z.url(), subject: id });
const revision = z.number().int().nonnegative();
const bindingState = z.enum(["local", "unbound", "bound"]);
const identitySource = z.enum(["local", "company"]);
const timestamp = z.string().datetime();

export const platformUserViewSchema = z.object({
  id: z.string(), name: z.string(), email: z.string(), emailVerified: z.boolean(),
  role: z.string(), emergencyAdmin: z.boolean(), identitySource, externalId: externalId.nullable(),
  bindingState, suspended: z.boolean(), identity: identity.nullable(),
  expectedIssuer: z.string().nullable().describe("The only issuer allowed to claim a pending binding."),
  revision, createdAt: timestamp, provisionedAt: timestamp.nullable(), providerCheckedAt: timestamp.nullable(),
});
export type PlatformUserView = z.infer<typeof platformUserViewSchema>;

const result = z.object({ user: platformUserViewSchema });
const reason = z.string().trim().min(1).max(512).regex(/^[^\0]+$/).describe("Administrative reason for the audit log.");
const change = z.strictObject({ userId: id, expectedRevision: revision.optional(), reason });
const path = "/api/v1/platform/users";
const userPath = path + "/{userId}";

export const USER_OPERATIONS = {
  "platform/users/list": {
    helper: { name: "listPlatformUsers" }, method: "GET", path,
    params: z.strictObject({
      cursor: id.optional(), limit: z.coerce.number<number>().int().min(1).max(500).optional(),
      identitySource: identitySource.optional(), bindingState: bindingState.optional(),
      status: z.enum(["active", "suspended"]).optional().describe("Active means not suspended; it does not imply SSO admission."),
      email: z.email().optional(), externalId: externalId.optional(),
      search: id.optional().describe("Substring of the name, email or external ID."),
    }),
    result: z.object({ users: z.array(platformUserViewSchema), nextCursor: z.string().nullable() }),
  },
  "platform/users/get": {
    helper: { name: "getPlatformUser" }, method: "GET", path: path + "/lookup",
    params: z.strictObject({ userId: id.optional(), externalId: externalId.optional() })
      .refine(p => !!p.userId !== !!p.externalId, "Specify exactly one of userId and externalId."),
    result,
  },
  "platform/users/put": {
    helper: { name: "putPlatformUser" }, method: "PUT", path,
    params: z.strictObject({
      externalId, name: z.string().trim().min(1).max(256).regex(/^[^\0]+$/), email: z.email().max(320),
      identity: identity.optional().describe("Pre-bind the exact company issuer and subject instead of waiting for a matching first login."),
      adoptUserId: id.optional().describe("Explicitly associate an existing company user with this external ID. Requires expectedRevision."),
      expectedRevision: revision.optional(),
    }).refine(p => !p.adoptUserId || p.expectedRevision !== undefined, "Adoption requires expectedRevision."),
    result: result.extend({ created: z.boolean() }),
  },
  "platform/users/reset-identity": {
    helper: { name: "resetPlatformUserIdentity" }, method: "POST", path: userPath + "/reset-identity",
    params: change.extend({ expectedRevision: revision, identity: identity.optional().describe("Exact replacement identity; omit to await a new binding from the configured issuer.") }),
    result,
  },
  "platform/users/suspend": { helper: { name: "suspendPlatformUser" }, method: "POST", path: userPath + "/suspend", params: change, result },
  "platform/users/restore": { helper: { name: "restorePlatformUser" }, method: "POST", path: userPath + "/restore", params: change, result },
} as const;
