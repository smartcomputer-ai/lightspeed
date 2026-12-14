import { useQuery } from "@tanstack/react-query";
import type {
  ApplicationList, ApplicationPublication, ApplicationView, OAuthAppCreate, PlatformOperationResult,
} from "@lightspeed-ai/platform-shared";
import { api } from "@/api";
import type { ResourceStatusInfo } from "@/lib/resource-status";

export type { ApplicationList, ApplicationPublication, ApplicationView };
export type ApplicationAccess = NonNullable<ApplicationPublication["access"]>;
export type ApplicationTarget = ApplicationPublication["target"];

/// Where applications are listed and published: a universe, addressed by its
/// Platform id, or an organization.
export type ApplicationScope =
  | { kind: "universe"; universeId: string }
  | { kind: "organization"; organizationId: string };

/// The path an app behind private access reads its visitor's identity from.
export const APPLICATION_IDENTITY_PATH = "/.lightspeed/me";

export const ACCESS_LABELS: Record<ApplicationAccess, string> = { private: "Private", public: "Public" };

function scopePath(scope: ApplicationScope): string {
  return scope.kind === "universe"
    ? `/api/ui/universes/${encodeURIComponent(scope.universeId)}/applications`
    : `/api/ui/organizations/${encodeURIComponent(scope.organizationId)}/applications`;
}

/// Every applications list shares this prefix, so a change in one scope
/// refreshes the others: an organization lists its universes' apps too.
export const APPLICATIONS_QUERY_KEY = ["applications"] as const;
export const applicationsQueryKey = (scope: ApplicationScope) =>
  [...APPLICATIONS_QUERY_KEY, scope.kind, scope.kind === "universe" ? scope.universeId : scope.organizationId] as const;

export function useApplications(scope: ApplicationScope, enabled = true) {
  return useQuery({
    queryKey: applicationsQueryKey(scope),
    queryFn: ({ signal }) => api<ApplicationList>("GET", scopePath(scope), undefined, signal),
    enabled,
  });
}

export function publishApplication(scope: ApplicationScope, publication: ApplicationPublication) {
  return api<{ application: ApplicationView }>("POST", scopePath(scope), publication);
}

/// Removes the application's address. An application that people also sign
/// in to keeps its sign-in; any other one is removed.
export function unpublishApplication(scope: ApplicationScope, applicationId: string) {
  return api<{ unpublished: true }>("DELETE", `${scopePath(scope)}/${encodeURIComponent(applicationId)}/publication`);
}

/// Adds "Sign in with Lightspeed" to an existing application. The client
/// secret is returned once.
export function enableApplicationSignIn(organizationId: string, applicationId: string, input: OAuthAppCreate) {
  return api<PlatformOperationResult<"platform/organizations/apps/create">>(
    "POST",
    `/api/ui/organizations/${encodeURIComponent(organizationId)}/applications/${encodeURIComponent(applicationId)}/oauth`,
    input,
  );
}

/// The published application whose address reaches this environment.
export function environmentApplication(list: ApplicationList | undefined, environmentId: string): ApplicationView | undefined {
  return list?.applications.find(({ endpoint }) =>
    endpoint?.target.kind === "environment" && endpoint.target.environmentId === environmentId);
}

export function applicationStatus(application: ApplicationView): ResourceStatusInfo {
  if (!application.enabled) return { label: "Disabled", tone: "neutral" };
  if (!application.endpoint) return { label: "Sign-in only", tone: "neutral" };
  return { label: "Published", tone: "positive" };
}

export function accessDescription(access: ApplicationAccess, scope: "universe" | "organization"): string {
  return access === "public"
    ? "Anyone with the address can open it, without signing in."
    : scope === "universe"
      ? "Only signed-in members who can use this universe's resources can open it."
      : "Only signed-in members of this organization can open it.";
}
