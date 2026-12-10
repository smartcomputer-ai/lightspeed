import { useParams } from "react-router-dom";
import { useOrganizations } from "@/lib/platform-api";
import type { DeploymentAction, OrganizationAction } from "@lightspeed-ai/platform-shared";
import { isTeamOrOwnOrganization, organizationAllows, useDeploymentPermissions } from "@/lib/permissions";
import { useUniverses } from "@/lib/universes";

export const organizationAdminPath = (id: string) =>
  `/admin/organizations/${encodeURIComponent(id)}`;
export const organizationLabel = (
  organization: { name: string; personal?: boolean },
  distinguishPersonal = false,
) =>
  organization.personal
    ? distinguishPersonal
      ? `Personal · ${organization.name}`
      : "Personal"
    : organization.name;

/// The organization actions that make an organization's admin area worth
/// showing. Creating universes alone does not.
const ADMINISTRATIVE_ACTIONS: readonly OrganizationAction[] = ["administerUniverses", "manageMembers", "manageServiceUsers", "managePolicy"];

/** Navigation hints only; the server authorizes every organization and universe operation. */
export function useAdminAccess() {
  const deployment = useDeploymentPermissions();
  const organizations = useOrganizations();
  const universes = useUniverses();
  const { organizationId } = useParams();
  const administersUniverseIn = (id: string) =>
    universes.data?.some((universe) => universe.organizationId === id && universe.actions?.includes("administer")) === true;
  // A personal organization has nothing to administer for its owner: its
  // universes are in the switcher and its keys in Settings. Platform Admins
  // still reach every organization.
  const administersOrganizations = deployment.can("administerOrganizations");
  const administrable = (organizations.data?.organizations ?? []).filter(
    (organization) =>
      (!organization.personal || administersOrganizations) &&
      (ADMINISTRATIVE_ACTIONS.some((action) => organizationAllows(organization, action)) ||
        administersUniverseIn(organization.id)),
  );
  const selected = administrable.find((organization) => organization.id === organizationId);
  // Platform Admins switch between every team organization; others list only
  // the organizations they belong to, plus the inherited one on screen.
  const manageable = administrable.filter(
    (organization) => isTeamOrOwnOrganization(organization) &&
      (administersOrganizations || organization.direct !== false || organization.id === selected?.id),
  );
  const deploymentArea = PLATFORM_AREA_ACTIONS.some((action) => deployment.can(action));
  return {
    selected,
    /** The organizations the caller may administer, own or inherited. */
    administrable,
    /** The organizations to list in the switcher. */
    manageable,
    canCreate: organizations.data?.canCreate ?? false,
    /** Whether the caller holds `action` in the organization on screen. */
    organization: (action: OrganizationAction) => organizationAllows(selected, action),
    /** The organization's universe list: for its administrators and for Owners of any of its universes. */
    universes: !!selected && (organizationAllows(selected, "administerUniverses") || administersUniverseIn(selected.id)),
    deployment: deployment.can,
    any: deploymentArea || administrable.length > 0 || organizations.data?.canCreate === true,
    isLoading: organizations.isLoading || universes.isLoading,
    error: organizations.error ?? universes.error,
  };
}

/// The deployment actions behind the Platform admin pages.
export const PLATFORM_AREA_ACTIONS: readonly DeploymentAction[] = [
  "administerOrganizations", "manageUsers", "configureDeployment", "manageVaults", "manageTemplates", "readAudit", "manageUnclaimedUniverses",
];
