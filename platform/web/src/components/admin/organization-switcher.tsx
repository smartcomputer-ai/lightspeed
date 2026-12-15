import { useState } from "react";
import { Link, useLocation, useNavigate } from "react-router-dom";
import { useQueryClient } from "@tanstack/react-query";
import type { OrganizationAction } from "@lightspeed-ai/platform-shared";
import { organizationLabel, useAdminAccess } from "@/lib/admin-access";
import { CreateOrganizationDialog } from "@/components/admin/organization-dialogs";
import { switchedOrganizationPath } from "@/components/admin/organization-nav";
import {
  DropdownMenu,
  DropdownMenuTrigger,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
} from "@/components/ui/dropdown-menu";
import {
  SidebarMenu,
  SidebarMenuItem,
  SidebarMenuButton,
  SidebarGroupLabel,
  useSidebar,
} from "@/components/ui/sidebar";
import { AddIcon, BackIcon, SwitcherIcon, UserIcon } from "@/icons";

export function OrganizationSwitcher() {
  const access = useAdminAccess();
  const { state, isMobile } = useSidebar();
  const compact = !isMobile && state === "collapsed";
  const label = access.selected
    ? organizationLabel(access.selected, access.deployment("administerOrganizations"))
    : "Select organization";
  const navigate = useNavigate();
  const { pathname } = useLocation();
  const client = useQueryClient();
  const [createOpen, setCreateOpen] = useState(false);
  return (
    <>
      <SidebarMenu>
        <SidebarMenuItem>
          <SidebarMenuButton render={<Link to="/" />} tooltip="Back to universes">
            <BackIcon />
            <span>Back to universes</span>
          </SidebarMenuButton>
        </SidebarMenuItem>
      </SidebarMenu>
      {/* A collapsed group label normally slides up, which would cover Back here. */}
      {!compact && <SidebarGroupLabel render={<h2 />}>Organizations</SidebarGroupLabel>}
      <SidebarMenu>
        <SidebarMenuItem>
          <DropdownMenu>
            <DropdownMenuTrigger
              render={
                <SidebarMenuButton
                  size="lg"
                  variant="outline"
                  className="h-(--sidebar-header-button-height) group-data-[collapsible=icon]:justify-center group-data-[collapsible=icon]:[&_svg]:size-5"
                  aria-label={`Switch organization: ${label}`}
                  tooltip={label}
                />
              }
            >
              <UserIcon />
              {!compact && <>
                <span className="flex-1 truncate text-sm font-medium">{label}</span>
                <SwitcherIcon />
              </>}
            </DropdownMenuTrigger>
            <DropdownMenuContent
              align="start"
              className="max-h-[70dvh] min-w-56 overflow-y-auto"
            >
              {access.manageable.map((organization) => (
                <DropdownMenuItem
                  key={organization.id}
                  onClick={() => navigate(switchedOrganizationPath(organization, pathname))}
                >
                  {organizationLabel(organization, access.deployment("administerOrganizations"))}
                </DropdownMenuItem>
              ))}
              {access.canCreate && (
                <>
                  <DropdownMenuSeparator />
                  <DropdownMenuItem onClick={() => setCreateOpen(true)}>
                    <AddIcon />
                    New organization
                  </DropdownMenuItem>
                </>
              )}
            </DropdownMenuContent>
          </DropdownMenu>
        </SidebarMenuItem>
      </SidebarMenu>
      {createOpen && (
        <CreateOrganizationDialog
          close={() => setCreateOpen(false)}
          saved={async (id) => {
            await client.invalidateQueries({ queryKey: ["organizations"] });
            setCreateOpen(false);
            // What the caller may do there comes with the refreshed list.
            const created = client.getQueryData<{ organizations: { id: string; actions?: OrganizationAction[] }[] }>(["organizations"])
              ?.organizations.find((organization) => organization.id === id);
            navigate(switchedOrganizationPath(created ?? { id }, pathname));
          }}
        />
      )}
    </>
  );
}
