import { useId, useState, type FormEvent } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import {
  ACCESS_LABELS, APPLICATIONS_QUERY_KEY, accessDescription, publishApplication,
  type ApplicationAccess, type ApplicationList, type ApplicationScope, type ApplicationTarget, type ApplicationView,
} from "@/lib/applications";
import { Button } from "@/components/ui/button";
import { ButtonGroup } from "@/components/ui/button-group";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";

/// Publishes an environment, or one of the services the deployment approved
/// for this scope, at a new address the Platform assigns. Private is the
/// default; Public is offered only where the deployment, and the service,
/// allow it.
export function PublishApplicationDialog({ scope, list, environment, close, published }: {
  scope: ApplicationScope;
  list: ApplicationList;
  /// Publish this environment; without it, choose an approved service.
  environment?: { environmentId: string; name: string };
  close: () => void;
  published?: (application: ApplicationView) => void;
}) {
  const id = useId();
  const client = useQueryClient();
  const [name, setName] = useState(environment?.name ?? "");
  const [applicationId, setApplicationId] = useState("new");
  // The organization overview also lists its universes' apps. A publication
  // must stay in the exact scope of the application being hosted.
  const candidates = list.applications.filter(app => app.enabled && app.canManage && app.clientId && !app.endpoint &&
    (scope.kind === "universe" ? app.universeId !== null : app.universeId === null));
  const existing = candidates.find(app => app.id === applicationId);
  // OAuth details belong to the organization's page only.
  const showOAuth = scope.kind === "organization";
  const [serviceId, setServiceId] = useState(list.services[0]?.id ?? "");
  const [chosen, setChosen] = useState<ApplicationAccess>("private");
  const service = list.services.find((candidate) => candidate.id === serviceId);
  const publicAllowed = list.allowPublic && (environment ? true : service?.allowPublic === true);
  // A choice the target no longer allows falls back to Private.
  const access: ApplicationAccess = publicAllowed ? chosen : "private";
  const target: ApplicationTarget | null = environment
    ? { kind: "environment", environmentId: environment.environmentId }
    : service ? { kind: "service", serviceId: service.id } : null;
  const publish = useMutation({
    mutationFn: () => publishApplication(scope, {
      ...(existing ? { name: existing.name, applicationId: existing.id } : { name: name.trim() }), access, target: target!,
    }),
    onSuccess: async ({ application }) => {
      await client.invalidateQueries({ queryKey: APPLICATIONS_QUERY_KEY });
      published?.(application);
      close();
    },
  });
  const ready = Boolean(target && (applicationId === "new" ? name.trim() : existing));
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (ready && !publish.isPending) publish.mutate();
  };
  return (
    <Dialog open onOpenChange={(open) => { if (!open && !publish.isPending) close(); }}>
      <DialogContent className="sm:max-w-lg" showCloseButton={!publish.isPending}>
        <DialogHeader>
          <DialogTitle>{environment ? "Publish application" : "Publish service"}</DialogTitle>
          <DialogDescription>
            {environment
              ? `${environment.name} gets its own address for the web app it serves.`
              : "An approved service gets its own address. Only services your deployment configured are offered."}
          </DialogDescription>
        </DialogHeader>
        <form className="grid gap-5" onSubmit={submit} aria-label="Publish application">
          {candidates.length > 0 && (
            <Field>
              <FieldLabel htmlFor={`${id}-application`}>Application</FieldLabel>
              <Select value={applicationId} onValueChange={(value) => value !== null && setApplicationId(value)}>
                <SelectTrigger id={`${id}-application`} aria-label="Application"><SelectValue>{existing?.name ?? "New application"}</SelectValue></SelectTrigger>
                <SelectContent>
                  <SelectItem value="new">New application</SelectItem>
                  {candidates.map(app => (
                    <SelectItem key={app.id} value={app.id}>
                      {showOAuth ? `${app.name} (${app.clientId})` : `${app.name} · existing application`}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              {existing && (
                <FieldDescription>
                  {showOAuth
                    ? "Publishing gives this application an address and keeps its OAuth integration. Only publish code you trust."
                    : "Publishing gives this existing application an address. Only publish code you trust."}
                </FieldDescription>
              )}
            </Field>
          )}
          {applicationId === "new" && <Field>
            <FieldLabel htmlFor={`${id}-name`}>Name</FieldLabel>
            <Input id={`${id}-name`} value={name} onChange={(event) => setName(event.target.value)}
              required maxLength={120} autoFocus />
            <FieldDescription>People see it in the applications list.</FieldDescription>
          </Field>}
          {!environment && (
            <Field>
              <FieldLabel htmlFor={`${id}-service`}>Service</FieldLabel>
              <Select value={serviceId} onValueChange={(value) => value !== null && setServiceId(value)}>
                <SelectTrigger id={`${id}-service`} aria-label="Service"><SelectValue /></SelectTrigger>
                <SelectContent>
                  {list.services.map((candidate) => <SelectItem key={candidate.id} value={candidate.id}>{candidate.name}</SelectItem>)}
                </SelectContent>
              </Select>
            </Field>
          )}
          <Field>
            <FieldLabel id={`${id}-access`}>Access</FieldLabel>
            <ButtonGroup variant="outline" aria-labelledby={`${id}-access`}>
              {(["private", "public"] as const).map((option) => (
                <Button key={option} type="button" size="sm" aria-pressed={access === option}
                  disabled={publish.isPending || (option === "public" && !publicAllowed)}
                  onClick={() => setChosen(option)}>
                  {ACCESS_LABELS[option]}
                </Button>
              ))}
            </ButtonGroup>
            <FieldDescription>
              {accessDescription(access, scope.kind)}
              {!publicAllowed && " Public access is not allowed here."}
            </FieldDescription>
          </Field>
          {publish.error && <p role="alert" className="text-sm text-destructive">{publish.error.message}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" disabled={publish.isPending} onClick={close}>Cancel</Button>
            <Button type="submit" disabled={!ready || publish.isPending}>{publish.isPending ? "Publishing…" : "Publish"}</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
