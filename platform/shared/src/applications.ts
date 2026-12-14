import { z } from "zod";

// A publication names an approved target, never an upstream URL, port or
// hostname. The authenticated route supplies the organization and universe.
export const applicationServiceIdSchema = z.string().regex(/^[a-z0-9][a-z0-9_-]{0,62}$/);
export const applicationPublicationSchema = z.strictObject({
  name: z.string().trim().min(1).max(120),
  applicationId: z.uuid().optional(),
  access: z.enum(["private", "public"]).optional(),
  target: z.discriminatedUnion("kind", [
    z.strictObject({ kind: z.literal("environment"), environmentId: z.string().min(1).max(256) }),
    z.strictObject({ kind: z.literal("service"), serviceId: applicationServiceIdSchema }),
  ]),
});
export type ApplicationPublication = z.infer<typeof applicationPublicationSchema>;
export interface ApplicationService { id: string; name: string }
export interface ApplicationView {
  id: string;
  organizationId: string;
  universeId: string | null;
  name: string;
  enabled: boolean;
  clientId: string | null;
  endpoint: {
    origin: string;
    access: "private" | "public";
    target: ApplicationPublication["target"];
  } | null;
  canManage: boolean;
}
export interface ApplicationList {
  applications: ApplicationView[];
  services: (ApplicationService & { allowPublic: boolean })[];
  canPublish: boolean;
  allowPublic: boolean;
}
