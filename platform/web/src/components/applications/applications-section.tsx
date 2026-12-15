import { useRef, useState, type ReactNode } from "react";
import { useUniverses } from "@/lib/universes";
import { applicationStatus, useApplications, type ApplicationScope, type ApplicationView } from "@/lib/applications";
import { AddIcon, ApplicationIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { TableCell } from "@/components/ui/table";
import { EmptyState, LoadingNote, SectionHeader } from "@/components/page";
import { ReadError } from "@/components/read-error";
import { ResourceIdentityCell, ResourceRow, ResourceStatusBadge, ResourceTable, ResourceValue } from "@/components/resource-table";
import { AppSecretDialog, type AppSecret } from "@/components/admin/organization-apps";
import { ApplicationAccessNote, ApplicationAddress, ApplicationDetailsDialog, applicationTargetLabel } from "./application-details";
import { PublishApplicationDialog } from "./publish-application-dialog";

/// A scope's applications in one list: published environments and approved
/// services. OAuth integrations, including apps with only one, appear only in
/// the organization's list, where `canManageOAuth` (organization
/// administration) manages them; `actions` adds controls to the header.
export function ApplicationsSection({ scope, canManageOAuth = false, actions, emptyHint }: {
  scope: ApplicationScope;
  canManageOAuth?: boolean;
  actions?: ReactNode;
  emptyHint: ReactNode;
}) {
  const list = useApplications(scope);
  const universes = useUniverses();
  const [publishing, setPublishing] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  // Only this state holds a one-time secret; it is dropped when its dialog closes.
  const [secret, setSecret] = useState<AppSecret | null>(null);
  const triggerRef = useRef<HTMLElement | null>(null);
  const showOAuth = scope.kind === "organization";
  const applications = (list.data?.applications ?? []).filter((application) => showOAuth || application.endpoint);
  const selected = applications.find((application) => application.id === selectedId) ?? null;
  const universeOf = (application: ApplicationView) =>
    universes.data?.find((universe) => universe.lightspeedUniverseId === application.universeId);
  // A universe's application is unpublished in that universe, even from the
  // organization's list.
  const unpublishScope = (application: ApplicationView): ApplicationScope | null => {
    if (scope.kind === "universe" || !application.universeId) return scope;
    const universe = universeOf(application);
    return universe ? { kind: "universe", universeId: universe.id } : null;
  };
  const canPublishService = Boolean(list.data?.canPublish && list.data.services.length);
  return (
    <>
      <SectionHeader title="Applications"
        description="Web apps with their own address. Lightspeed authenticates visitors to private apps."
        actions={(canPublishService || actions) && (
          <div className="flex flex-wrap gap-2">
            {actions}
            {canPublishService && (
              <Button size="sm" onClick={() => setPublishing(true)}>
                <AddIcon data-icon="inline-start" />
                Publish service
              </Button>
            )}
          </div>
        )} />
      {list.isPending && <LoadingNote />}
      {list.error && <ReadError error={list.error} loading={!list.data} prefix="Applications unavailable" />}
      {list.data && applications.length === 0 && (
        <EmptyState icon={ApplicationIcon} title="No applications yet">{emptyHint}</EmptyState>
      )}
      {applications.length > 0 && (
        <ResourceTable label="Applications" columns={["Application", "Address", "Serves", "Status"]}>
          {applications.map((application) => (
            <ResourceRow key={application.id} name={application.name}
              onOpen={(trigger) => { triggerRef.current = trigger; setSelectedId(application.id); }}>
              <ResourceIdentityCell name={application.name}
                subtitle={scope.kind === "organization" ? universeOf(application)?.name ?? (application.universeId ? "Universe" : "Organization-wide") : undefined}
                compactDescription={application.endpoint?.origin ?? "OAuth only"} />
              <TableCell className="hidden max-w-72 sm:table-cell">
                <ResourceValue description={application.endpoint ? (application.endpoint.access === "private" ? "Private" : "Public") : undefined} mono={Boolean(application.endpoint)}>
                  {application.endpoint?.origin ?? "Not published"}
                </ResourceValue>
              </TableCell>
              <TableCell className="hidden sm:table-cell"><ResourceValue>{applicationTargetLabel(application, list.data)}</ResourceValue></TableCell>
              <TableCell><ResourceStatusBadge status={applicationStatus(application)} /></TableCell>
            </ResourceRow>
          ))}
        </ResourceTable>
      )}
      {publishing && list.data && (
        <PublishApplicationDialog scope={scope} list={list.data} close={() => setPublishing(false)} />
      )}
      <ApplicationDetailsDialog application={selected} list={list.data} finalFocus={triggerRef}
        unpublishScope={selected ? unpublishScope(selected) : null} showOAuth={showOAuth} canManageOAuth={showOAuth && canManageOAuth}
        universeName={selected ? universeOf(selected)?.name : undefined}
        onSecret={(result) => setSecret(result)} onOpenChange={(open) => { if (!open) setSelectedId(null); }} />
      <AppSecretDialog key={secret?.clientSecret} secret={secret} close={() => setSecret(null)} />
    </>
  );
}

/// The organization's own applications this caller may open, beside a
/// universe's. Read only: they are managed in the organization's admin pages.
export function OrganizationWideApplications({ organizationId }: { organizationId: string }) {
  const list = useApplications({ kind: "organization", organizationId });
  const applications = (list.data?.applications ?? []).filter((application) => !application.universeId && application.endpoint);
  if (!applications.length) return null;
  return (
    <section className="mt-10" aria-label="Organization applications">
      <SectionHeader title="Organization applications" description="Shared across the organization's universes." />
      <ul className="grid gap-3">
        {applications.map((application) => (
          <li key={application.id} className="grid gap-1 rounded-lg border p-3">
            <span className="text-sm font-medium">{application.name}</span>
            <ApplicationAddress application={application} />
            <ApplicationAccessNote application={application} />
          </li>
        ))}
      </ul>
    </section>
  );
}
