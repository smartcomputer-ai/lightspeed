import { applicationServiceIdSchema } from "@lightspeed-ai/platform-shared";
import { z } from "zod";
import type { AppContext } from "./context.js";

// Only deployment configuration can name a network destination. Requiring an
// explicit null for organization-wide access keeps a missing scope fail-closed.
const services = z.array(z.strictObject({
  id: applicationServiceIdSchema,
  name: z.string().trim().min(1).max(120),
  origin: z.string(),
  organizationId: z.string().trim().min(1),
  universeId: z.uuid().nullable(),
  allowPublic: z.boolean().default(false),
}));
export type ApprovedApplicationService = z.infer<typeof services>[number];

export function applicationServicesFromEnv(raw: string | undefined, applicationBaseUrl: string | undefined,
  reservedOrigins: (string | undefined)[]): ApprovedApplicationService[] {
  if (!raw?.trim()) return [];
  const invalid = () => new Error("LIGHTSPEED_PLATFORM_APPLICATION_SERVICES must be a JSON array of unique, scoped services with dedicated HTTP(S) origins");
  let input: unknown;
  try { input = JSON.parse(raw); } catch { throw invalid(); }
  const parsed = services.safeParse(input);
  if (!parsed.success) throw invalid();
  const suffix = applicationBaseUrl && new URL(applicationBaseUrl).hostname;
  const reserved = new Set(reservedOrigins.map(origin => origin && URL.parse(origin)?.host));
  const ids = new Set<string>();
  for (const service of parsed.data) {
    const url = URL.parse(service.origin);
    if (!suffix || !url || !["http:", "https:"].includes(url.protocol) || url.origin !== service.origin ||
        url.hostname.endsWith(".") || reserved.has(url.host) || url.hostname === suffix || url.hostname.endsWith(`.${suffix}`) ||
        ids.has(service.id)) throw invalid();
    ids.add(service.id);
  }
  return parsed.data;
}

// Check current deployment policy at request time as well as at publication.
export function approvedService(ctx: AppContext, organizationId: string, universeId: string | null, serviceId: string) {
  return ctx.env.applicationServices?.find(service => service.id === serviceId &&
    service.organizationId === organizationId && service.universeId === universeId);
}
