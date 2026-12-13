import { useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { platformApi } from "@/lib/platform-api";
import { AddIcon, SignInIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { TableCell } from "@/components/ui/table";
import { EmptyState, LoadingNote, SectionHeader } from "@/components/page";
import { ReadError } from "@/components/read-error";
import { ResourceIdentityCell, ResourceRow, ResourceStatusBadge, ResourceTable, ResourceValue } from "@/components/resource-table";
import {
  AppDetailsDialog, AppSecretDialog, NewAppDialog, appStatus, appsQueryKey, universeScopeLabel, type AppSecret,
} from "@/components/admin/organization-apps";

/// The apps people sign in to with their Lightspeed account, managed by
/// whoever manages the organization's service users.
export function OrganizationAppsSection({ organizationId }: { organizationId: string }) {
  const apps = useQuery({
    queryKey: appsQueryKey(organizationId),
    queryFn: () => platformApi("platform/organizations/apps/list", { organizationId }),
  });
  const [creating, setCreating] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  // Only this state holds a one-time secret; it is dropped when its dialog closes.
  const [secret, setSecret] = useState<AppSecret | null>(null);
  const triggerRef = useRef<HTMLElement | null>(null);
  const selected = apps.data?.apps.find((app) => app.clientId === selectedId) ?? null;
  return (
    <>
      <SectionHeader title="Apps"
        description="Apps act as the signed-in person in the universes you choose."
        actions={(
          <Button size="sm" onClick={() => setCreating(true)}>
            <AddIcon data-icon="inline-start" />
            New app
          </Button>
        )} />
      {apps.isPending && <LoadingNote />}
      {apps.error && <ReadError error={apps.error} loading={!apps.data} prefix="Apps unavailable" />}
      {apps.data?.apps.length === 0 && (
        <EmptyState icon={SignInIcon} title="No apps yet">
          Register an app, such as an internal dashboard, so people sign in to it with their Lightspeed account.
        </EmptyState>
      )}
      {!!apps.data?.apps.length && (
        <ResourceTable label="Apps" columns={["App", "Redirect URIs", "Universes", "Status"]}>
          {apps.data.apps.map((app) => (
            <ResourceRow key={app.clientId} name={app.name} onOpen={(trigger) => { triggerRef.current = trigger; setSelectedId(app.clientId); }}>
              <ResourceIdentityCell name={app.name} subtitle={app.clientId} mono compactDescription={universeScopeLabel(app.universes)} />
              <TableCell className="hidden max-w-64 sm:table-cell">
                <ResourceValue description={app.redirectUris.length > 1 ? `and ${app.redirectUris.length - 1} more` : undefined}>{app.redirectUris[0] ?? ""}</ResourceValue>
              </TableCell>
              <TableCell className="hidden sm:table-cell"><ResourceValue>{universeScopeLabel(app.universes)}</ResourceValue></TableCell>
              <TableCell><ResourceStatusBadge status={appStatus(app)} /></TableCell>
            </ResourceRow>
          ))}
        </ResourceTable>
      )}
      {creating && <NewAppDialog organizationId={organizationId} close={() => setCreating(false)}
        created={(result) => { setCreating(false); setSecret(result); }} />}
      <AppDetailsDialog organizationId={organizationId} app={selected} finalFocus={triggerRef}
        onSecret={(result) => { setSelectedId(null); setSecret(result); }} onOpenChange={(open) => { if (!open) setSelectedId(null); }} />
      <AppSecretDialog key={secret?.clientSecret} secret={secret} close={() => setSecret(null)} />
    </>
  );
}
