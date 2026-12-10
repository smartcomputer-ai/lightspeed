import { useQuery } from "@tanstack/react-query";
import { PLATFORM_OPERATIONS, type PlatformOperationId, type PlatformOperationParams, type PlatformOperationResult } from "@lightspeed-ai/platform-shared";
import { api } from "@/api";

/** Shared native API descriptors also drive SDK generation. */
export async function platformApi<K extends PlatformOperationId>(operation: K, params: PlatformOperationParams<K>): Promise<PlatformOperationResult<K>> {
  const spec = PLATFORM_OPERATIONS[operation];
  const body = { ...params } as Record<string, unknown>;
  const path = spec.path.replace(/\{([^}]+)\}/g, (_, key: string) => {
    const value = body[key];
    delete body[key];
    if (value === undefined) throw new Error(`Missing ${key}`);
    return encodeURIComponent(String(value));
  });
  if (spec.method !== "GET") return api<PlatformOperationResult<K>>(spec.method, path, Object.keys(body).length === 0 ? undefined : body);
  // A read takes its other parameters, such as a filter, in the query string.
  const query = new URLSearchParams();
  for (const [name, value] of Object.entries(body)) {
    if (value === undefined || value === null) continue;
    if (typeof value !== "string" && typeof value !== "number" && typeof value !== "boolean") throw new Error(`Invalid query parameter ${name}`);
    query.set(name, String(value));
  }
  return api<PlatformOperationResult<K>>("GET", query.toString() ? `${path}?${query}` : path);
}

/** An organization as a person sees it, with their role and actions there.
 * The list's other entry shape, a bare id, handle and name, is given only to
 * a deployment workload, which never signs in to the web app. */
export type OrganizationView = Extract<PlatformOperationResult<"platform/organizations/list">["organizations"][number], { actions: unknown }>;
export type OrganizationList = Omit<PlatformOperationResult<"platform/organizations/list">, "organizations"> & { organizations: OrganizationView[] };

export function useOrganizations() {
  return useQuery({ queryKey: ["organizations"], queryFn: async () => await platformApi("platform/organizations/list", {}) as OrganizationList });
}
