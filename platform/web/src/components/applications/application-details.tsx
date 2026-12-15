import { useState, type FormEvent, type RefObject } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { platformApi } from "@/lib/platform-api";
import {
  ACCESS_LABELS, APPLICATIONS_QUERY_KEY, accessDescription, applicationStatus,
  addApplicationOAuth, unpublishApplication, type ApplicationList, type ApplicationScope, type ApplicationView,
} from "@/lib/applications";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { ConfirmDangerButton } from "@/components/confirm-danger-button";
import { ReadError } from "@/components/read-error";
import { LoadingNote } from "@/components/page";
import { ResourceStatus } from "@/components/resource-table";
import { ResourceActions, ResourceDetail, ResourceDetailsDialog, ResourceDetailsGrid } from "@/components/resource-details-dialog";
import {
  AppDetails, AppFields, appsQueryKey, draftOf, draftValues, type AppSecret,
} from "@/components/admin/organization-apps";

/// What an application serves, in words.
export function applicationTargetLabel(application: ApplicationView, list: ApplicationList | undefined): string {
  const target = application.endpoint?.target;
  if (!target) return "Nothing published";
  if (target.kind === "environment") return `Environment ${target.environmentId}`;
  return list?.services.find((service) => service.id === target.serviceId)?.name ?? `Service ${target.serviceId}`;
}

export function ApplicationAddress({ application }: { application: ApplicationView }) {
  const endpoint = application.endpoint;
  if (!endpoint) return <span className="text-muted-foreground">Not published</span>;
  return (
    <span className="flex flex-wrap items-center gap-2">
      <a className="font-mono text-xs text-primary underline-offset-4 hover:underline" href={endpoint.origin} target="_blank" rel="noreferrer">
        {endpoint.origin}
      </a>
      <Badge variant={endpoint.access === "public" ? "outline" : "secondary"}>{ACCESS_LABELS[endpoint.access]}</Badge>
    </span>
  );
}

/// Who can open an application.
export function ApplicationAccessNote({ application }: { application: ApplicationView }) {
  const endpoint = application.endpoint;
  if (!endpoint) return null;
  return (
    <p className="text-xs text-muted-foreground">
      {accessDescription(endpoint.access, application.universeId ? "universe" : "organization")}
    </p>
  );
}

/// An application's address, and on the organization's page its OAuth
/// integration. `unpublishScope` is where its publication is removed, null
/// when this caller cannot reach it there. `showOAuth` mentions an existing
/// integration; `canManageOAuth` is organization administration.
export function ApplicationDetailsDialog({ application, list, unpublishScope, showOAuth, canManageOAuth, universeName, onOpenChange, onSecret, finalFocus }: {
  application: ApplicationView | null;
  list: ApplicationList | undefined;
  unpublishScope: ApplicationScope | null;
  showOAuth: boolean;
  canManageOAuth: boolean;
  universeName?: string;
  onOpenChange: (open: boolean) => void;
  onSecret: (secret: AppSecret) => void;
  finalFocus?: RefObject<HTMLElement | null>;
}) {
  return (
    <ResourceDetailsDialog open={application !== null} onOpenChange={onOpenChange} finalFocus={finalFocus}
      title={application?.name ?? "Application"} description="A web app with its own address.">
      {application && (
        <ApplicationDetails key={application.id} application={application} list={list} unpublishScope={unpublishScope}
          showOAuth={showOAuth} canManageOAuth={canManageOAuth} universeName={universeName} onSecret={onSecret} onRemoved={() => onOpenChange(false)} />
      )}
    </ResourceDetailsDialog>
  );
}

function ApplicationDetails({ application, list, unpublishScope, showOAuth, canManageOAuth, universeName, onSecret, onRemoved }: {
  application: ApplicationView; list: ApplicationList | undefined; unpublishScope: ApplicationScope | null;
  showOAuth: boolean; canManageOAuth: boolean; universeName?: string; onSecret: (secret: AppSecret) => void; onRemoved: () => void;
}) {
  const client = useQueryClient();
  const [adding, setAdding] = useState(false);
  const keepsOAuth = showOAuth && Boolean(application.clientId);
  const unpublish = useMutation({
    mutationFn: () => unpublishApplication(unpublishScope!, application.id),
    onSuccess: async () => {
      await client.invalidateQueries({ queryKey: APPLICATIONS_QUERY_KEY });
      // Only the OAuth integration remains, or nothing this page lists.
      if (!keepsOAuth) onRemoved();
    },
  });
  return (
    <>
      <ResourceDetailsGrid>
        <ResourceDetail label="Address"><ApplicationAddress application={application} /></ResourceDetail>
        <ResourceDetail label="Status"><ResourceStatus status={applicationStatus(application)} /></ResourceDetail>
        <ResourceDetail label="Serves">{applicationTargetLabel(application, list)}</ResourceDetail>
        <ResourceDetail label="Universe">{application.universeId ? universeName ?? application.universeId : "Organization-wide"}</ResourceDetail>
      </ResourceDetailsGrid>
      <ApplicationAccessNote application={application} />
      {application.endpoint && application.canManage && unpublishScope && (
        <ResourceActions>
          {unpublish.error && <p role="alert" className="basis-full text-sm text-destructive">{unpublish.error.message}</p>}
          <ConfirmDangerButton label="Unpublish" title={`Unpublish ${application.name}?`} pending={unpublish.isPending}
            description={keepsOAuth
              ? "Its address stops working. Its OAuth integration stays."
              : application.clientId
                ? "Its address stops working. Publishing again gives it a new address."
                : "Its address stops working and the application is removed. Publishing again gives it a new address."}
            onConfirm={() => unpublish.mutate()} />
        </ResourceActions>
      )}
      {showOAuth && canManageOAuth && (
        <section className="grid gap-4 border-t pt-6" aria-label="OAuth integration">
          <div>
            <h3 className="text-sm font-medium">OAuth integration</h3>
            <p className="mt-1 text-xs text-muted-foreground">
              Gives the app OAuth client credentials so it can call Lightspeed APIs as a signed-in person, with no
              more than their own access. Private access does not need it: Lightspeed already authenticates visitors.
            </p>
          </div>
          {application.clientId ? (
            <OAuthIntegration application={application} clientId={application.clientId} onSecret={onSecret} />
          ) : (
            <div>
              <Button variant="outline" size="sm" onClick={() => setAdding(true)}>Add OAuth integration…</Button>
            </div>
          )}
        </section>
      )}
      {adding && <AddOAuthDialog application={application} close={() => setAdding(false)}
        added={(secret) => { setAdding(false); onSecret(secret); }} />}
    </>
  );
}

function OAuthIntegration({ application, clientId, onSecret }: {
  application: ApplicationView; clientId: string; onSecret: (secret: AppSecret) => void;
}) {
  const app = useQuery({
    queryKey: [...appsQueryKey(application.organizationId), clientId],
    queryFn: () => platformApi("platform/organizations/apps/read", { organizationId: application.organizationId, clientId }),
  });
  if (app.isPending) return <LoadingNote />;
  if (!app.data) return <ReadError error={app.error} loading={false} prefix="OAuth integration unavailable" />;
  return (
    <AppDetails organizationId={application.organizationId} app={app.data.app} onSecret={onSecret}
      lockedUniverseId={application.universeId ?? undefined}
      deleteDescription={application.endpoint
        ? "Its OAuth client stops working, and everyone signed in to the app through it is signed out. The application stays published."
        : undefined}
      onDeleted={() => undefined} />
  );
}

/// Adds an OAuth integration to an application. A universe's application
/// reaches only its universe. The client secret follows once.
function AddOAuthDialog({ application, close, added }: {
  application: ApplicationView; close: () => void; added: (secret: AppSecret) => void;
}) {
  const client = useQueryClient();
  const locked = application.universeId ?? undefined;
  const [draft, setDraft] = useState(() => ({ ...draftOf(undefined, locked), name: application.name }));
  const [submitted, setSubmitted] = useState(false);
  const values = draftValues(draft);
  const add = useMutation({
    mutationFn: () => addApplicationOAuth(application.organizationId, application.id, {
      name: values.name, redirectUris: values.redirectUris, universes: values.universes, tokenEndpointAuthMethod: values.tokenEndpointAuthMethod,
    }),
    onSuccess: async (secret) => {
      await Promise.all([
        client.invalidateQueries({ queryKey: APPLICATIONS_QUERY_KEY }),
        client.invalidateQueries({ queryKey: appsQueryKey(application.organizationId) }),
      ]);
      added(secret);
    },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    setSubmitted(true);
    if (!values.problem && values.name && !add.isPending) add.mutate();
  };
  return (
    <Dialog open onOpenChange={(open) => { if (!open && !add.isPending) close(); }}>
      <DialogContent className="max-h-[min(92dvh,800px)] overflow-y-auto sm:max-w-xl" showCloseButton={!add.isPending}>
        <DialogHeader>
          <DialogTitle>Add OAuth integration to {application.name}</DialogTitle>
          <DialogDescription>
            The app gets OAuth client credentials to call Lightspeed APIs as the people who sign in to it, with no
            more than their own access. Private access does not need this. Only add it if you trust everyone who can
            change the app's code.
          </DialogDescription>
        </DialogHeader>
        <form className="grid gap-5" onSubmit={submit} aria-label="OAuth integration">
          <AppFields organizationId={application.organizationId} draft={draft} onChange={setDraft} lockedUniverseId={locked} autoFocus />
          {submitted && values.problem && <p role="alert" className="text-sm text-destructive">{values.problem}</p>}
          {add.error && <p role="alert" className="text-sm text-destructive">{add.error.message}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" disabled={add.isPending} onClick={close}>Cancel</Button>
            <Button type="submit" disabled={add.isPending}>{add.isPending ? "Adding…" : "Add OAuth integration"}</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
