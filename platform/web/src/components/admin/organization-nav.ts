import type { ComponentType } from "react";
import { matchPath } from "react-router-dom";
import type { OrganizationAction } from "@lightspeed-ai/platform-shared";
import { ApiKeyIcon, ApplicationIcon, MemberIcon, SettingsIcon, UniversesIcon } from "@/icons";
import { organizationAdminPath } from "@/lib/admin-access";
import { organizationAllows } from "@/lib/permissions";

export interface OrganizationNavItem {
  /// Relative to the organization's admin path.
  path: string;
  icon: ComponentType;
  label: string;
  actions?: OrganizationAction[];
}

/// An organization's admin pages. Universes has no action of its own: it
/// opens for the organization's administrators and for Owners of any of its
/// universes.
export const ORGANIZATION_NAV: OrganizationNavItem[] = [
  { path: "universes", icon: UniversesIcon, label: "Universes" },
  { path: "members", icon: MemberIcon, label: "Members", actions: ["manageMembers"] },
  { path: "api-keys", icon: ApiKeyIcon, label: "API keys", actions: ["manageMembers"] },
  { path: "applications", icon: ApplicationIcon, label: "Applications", actions: ["manageServiceUsers"] },
  { path: "settings", icon: SettingsIcon, label: "Settings", actions: ["managePolicy"] },
];

/// Where switching to `target` goes from `pathname`: the same admin page of
/// the target organization, without the item open here, when the caller may
/// see it there; else the target's Universes, the page every organization
/// in the switcher offers.
export function switchedOrganizationPath(
  target: { id: string; actions?: readonly OrganizationAction[] },
  pathname: string,
): string {
  const section = matchPath("/admin/organizations/:organizationId/:section/*", pathname)?.params.section;
  const item = ORGANIZATION_NAV.find((candidate) => candidate.path === section);
  const kept = item?.actions?.some(action => organizationAllows(target, action)) ? item.path : "universes";
  return `${organizationAdminPath(target.id)}/${kept}`;
}
