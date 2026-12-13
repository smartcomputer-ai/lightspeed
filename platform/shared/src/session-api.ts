import { z } from "zod";

export const platformSessionViewSchema = z.object({
  principal: z.object({ kind: z.enum(["user", "serviceUser", "deploymentWorkload"]).describe("A person, an organization's service user, or a deployment workload: a pipeline the federation file names, which holds only the deployment actions the file gives it."), id: z.string(), name: z.string(), email: z.string().nullable() }),
  credential: z.object({ kind: z.enum(["session", "cliSession", "personalKey", "serviceUserKey", "federated", "oauthApp"]).describe("`oauthApp` is a token an organization app obtained when the person signed in to it."), id: z.string().describe("The credential's id; for a deployment workload, its name; for an app token, the app's client id.") }),
  session: z.object({ id: z.string(), createdAt: z.string().datetime(), expiresAt: z.string().datetime() }).nullable(),
});
export const SESSION_OPERATIONS = {
  "platform/session/read": { helper: { name: "readCurrentSession" }, method: "GET", path: "/api/v1/platform/session", params: z.object({}).strict(), result: platformSessionViewSchema },
  "platform/session/revoke": { helper: { name: "revokeCurrentSession" }, method: "DELETE", path: "/api/v1/platform/session", params: z.object({}).strict(), result: z.object({ revoked: z.literal(true) }) },
} as const;
