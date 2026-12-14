import { useState, type FormEvent, type RefObject } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { platformApi } from "@/lib/platform-api";
import {
  ACCESS_LABELS, APPLICATIONS_QUERY_KEY, APPLICATION_IDENTITY_PATH, accessDescription, applicationStatus,
  enableApplicationSignIn, unpublishApplication, type ApplicationList, type ApplicationScope, type ApplicationView,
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

/// Who can open an application, and for a private one where it learns who
/// is visiting.
export function ApplicationAccessNote({ application }: { application: ApplicationView }) {
  const endpoint = application.endpoint;
  if (!endpoint) return null;
  return (
    <p className="text-xs text-muted-foreground">
      {accessDescription(endpoint.access, application.universeId ? "universe" : "organization")}
      {endpoint.access === "private" && (
        <> The app reads the visitor's identity from <code className="font-mono">GET {APPLICATION_IDENTITY_PATH}</code>.</>
      )}
    </p>
  );
}

/// An application's address and sign-in. `unpublishScope` is where its
/// publication is removed, null when this caller cannot reach it there;
/// `canManageSignIn` is organization administration.
export function ApplicationDetailsDialog({ application, list, unpublishScope, canManageSignIn, universeName, onOpenChange, onSecret, finalFocus }: {
  application: ApplicationView | null;
  list: ApplicationList | undefined;
  unpublishScope: ApplicationScope | null;
  canManageSignIn: boolean;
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
          canManageSignIn={canManageSignIn} universeName={universeName} onSecret={onSecret} onRemoved={() => onOpenChange(false)} />
      )}
    </ResourceDetailsDialog>
  );
}

function ApplicationDetails({ application, list, unpublishScope, canManageSignIn, universeName, onSecret, onRemoved }: {
  application: ApplicationView; list: ApplicationList | undefined; unpublishScope: ApplicationScope | null;
  canManageSignIn: boolean; universeName?: string; onSecret: (secret: AppSecret) => void; onRemoved: () => void;
}) {
  const client = useQueryClient();
  const [enabling, setEnabling] = useState(false);
  const unpublish = useMutation({
    mutationFn: () => unpublishApplication(unpublishScope!, application.id),
    onSuccess: async () => {
      await client.invalidateQueries({ queryKey: APPLICATIONS_QUERY_KEY });
      // Only sign-in remains, or nothing at all.
      if (!application.clientId) onRemoved();
    },
  });
  return (
    <>
      <ResourceDetailsGrid>
        <ResourceDetail label="Address"><ApplicationAddress application={application} /></ResourceDetail>
        <ResourceDetail label="Status"><ResourceStatus status={applicationStatus(application)} /></ResourceDetail>
        <ResourceDetail label="Serves">{applicationTargetLabel(application, list)}</ResourceDetail>
        <ResourceDetail label="Universe">{application.universeId ? universeName ?? application.universeId : "Organization-wide"}</ResourceDetail>
        <ResourceDetail label="Sign in with Lightspeed" mono={Boolean(application.clientId)}>{application.clientId ?? "Off"}</ResourceDetail>
      </ResourceDetailsGrid>
      <ApplicationAccessNote application={application} />
      {application.endpoint && application.canManage && unpublishScope && (
        <ResourceActions>
          {unpublish.error && <p role="alert" className="basis-full text-sm text-destructive">{unpublish.error.message}</p>}
          <ConfirmDangerButton label="Unpublish" title={`Unpublish ${application.name}?`} pending={unpublish.isPending}
            description={application.clientId
              ? "Its address stops working. People can still sign in to it with Lightspeed."
              : "Its address stops working and the application is removed. Publishing again gives it a new address."}
            onConfirm={() => unpublish.mutate()} />
        </ResourceActions>
      )}
      {canManageSignIn && (
        <section className="grid gap-4 border-t pt-6" aria-label="Sign in with Lightspeed">
          <div>
            <h3 className="text-sm font-medium">Sign in with Lightspeed</h3>
            <p className="mt-1 text-xs text-muted-foreground">
              Lets the app call Lightspeed as the signed-in person, with their own access, after they agree.
            </p>
          </div>
          {application.clientId ? (
            <SignInSettings application={application} clientId={application.clientId} onSecret={onSecret} />
          ) : (
            <div>
              <Button variant="outline" size="sm" onClick={() => setEnabling(true)}>Enable sign-in…</Button>
            </div>
          )}
        </section>
      )}
      {enabling && <EnableSignInDialog application={application} close={() => setEnabling(false)}
        enabled={(secret) => { setEnabling(false); onSecret(secret); }} />}
    </>
  );
}

function SignInSettings({ application, clientId, onSecret }: {
  application: ApplicationView; clientId: string; onSecret: (secret: AppSecret) => void;
}) {
  const app = useQuery({
    queryKey: [...appsQueryKey(application.organizationId), clientId],
    queryFn: () => platformApi("platform/organizations/apps/read", { organizationId: application.organizationId, clientId }),
  });
  if (app.isPending) return <LoadingNote />;
  if (!app.data) return <ReadError error={app.error} loading={false} prefix="Sign-in settings unavailable" />;
  return (
    <AppDetails organizationId={application.organizationId} app={app.data.app} onSecret={onSecret}
      lockedUniverseId={application.universeId ?? undefined}
      deleteDescription={application.endpoint
        ? "No one can sign in to it any more, and everyone signed in to it is signed out. The application stays published."
        : undefined}
      onDeleted={() => undefined} />
  );
}

/// Adds sign-in to an application. A universe's application reaches only
/// its universe. The client secret follows once.
function EnableSignInDialog({ application, close, enabled }: {
  application: ApplicationView; close: () => void; enabled: (secret: AppSecret) => void;
}) {
  const client = useQueryClient();
  const locked = application.universeId ?? undefined;
  const [draft, setDraft] = useState(() => ({ ...draftOf(undefined, locked), name: application.name }));
  const [submitted, setSubmitted] = useState(false);
  const values = draftValues(draft);
  const enable = useMutation({
    mutationFn: () => enableApplicationSignIn(application.organizationId, application.id, {
      name: values.name, redirectUris: values.redirectUris, universes: values.universes, tokenEndpointAuthMethod: values.tokenEndpointAuthMethod,
    }),
    onSuccess: async (secret) => {
      await Promise.all([
        client.invalidateQueries({ queryKey: APPLICATIONS_QUERY_KEY }),
        client.invalidateQueries({ queryKey: appsQueryKey(application.organizationId) }),
      ]);
      enabled(secret);
    },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    setSubmitted(true);
    if (!values.problem && values.name && !enable.isPending) enable.mutate();
  };
  return (
    <Dialog open onOpenChange={(open) => { if (!open && !enable.isPending) close(); }}>
      <DialogContent className="max-h-[min(92dvh,800px)] overflow-y-auto sm:max-w-xl" showCloseButton={!enable.isPending}>
        <DialogHeader>
          <DialogTitle>Enable sign-in for {application.name}</DialogTitle>
          <DialogDescription>People sign in with Lightspeed and the app can act on their behalf. Only enable this if you trust everyone who can change its code.</DialogDescription>
        </DialogHeader>
        <form className="grid gap-5" onSubmit={submit} aria-label="Sign-in settings">
          <AppFields organizationId={application.organizationId} draft={draft} onChange={setDraft} lockedUniverseId={locked} autoFocus />
          {submitted && values.problem && <p role="alert" className="text-sm text-destructive">{values.problem}</p>}
          {enable.error && <p role="alert" className="text-sm text-destructive">{enable.error.message}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" disabled={enable.isPending} onClick={close}>Cancel</Button>
            <Button type="submit" disabled={enable.isPending}>{enable.isPending ? "Enabling…" : "Enable sign-in"}</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
