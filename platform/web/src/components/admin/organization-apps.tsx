import { useId, useState, type FormEvent, type RefObject } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import type { PlatformOperationResult } from "@lightspeed-ai/platform-shared";
import { platformApi } from "@/lib/platform-api";
import { useUniverses } from "@/lib/universes";
import type { ResourceStatusInfo } from "@/lib/resource-status";
import { APPLICATIONS_QUERY_KEY } from "@/lib/applications";
import { Button } from "@/components/ui/button";
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { SaveButton } from "@/components/ui/save-button";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import {
  AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { ConfirmDangerButton } from "@/components/confirm-danger-button";
import { ResourceActions, ResourceDetail, ResourceDetailsDialog, ResourceDetailsGrid } from "@/components/resource-details-dialog";
import { ResourceStatus } from "@/components/resource-table";
import { Checklist } from "@/components/api-keys/create-api-key-dialog";

export type OrganizationApp = PlatformOperationResult<"platform/organizations/apps/list">["apps"][number];
type AppUniverses = OrganizationApp["universes"];
type TokenAuthMethod = OrganizationApp["tokenEndpointAuthMethod"];
/// An app and its client secret, which the Platform returns only once.
export type AppSecret = PlatformOperationResult<"platform/organizations/apps/create">;

export const APP_SCOPES = ["openid", "profile", "email", "offline_access"] as const;
export const SIGN_OUT_WARNING = "Everyone signed in to this app will be signed out of it and must sign in again.";
const AUTH_METHOD_LABELS: Record<TokenAuthMethod, string> = {
  client_secret_basic: "HTTP Basic (client_secret_basic)",
  client_secret_post: "Form body (client_secret_post)",
};

export const appsQueryKey = (organizationId: string) => ["organization-apps", organizationId];

/// An OAuth integration belongs to an application, so both lists change together.
function refreshApps(client: ReturnType<typeof useQueryClient>, organizationId: string) {
  return Promise.all([
    client.invalidateQueries({ queryKey: appsQueryKey(organizationId) }),
    client.invalidateQueries({ queryKey: APPLICATIONS_QUERY_KEY }),
  ]);
}

export function appStatus(app: OrganizationApp): ResourceStatusInfo {
  return app.enabled ? { label: "Enabled", tone: "positive" } : { label: "Disabled", tone: "neutral" };
}

/// Where apps find the Platform as their OpenID provider.
export function appIssuer(origin = window.location.origin) {
  const issuer = `${origin}/api/auth`;
  return { issuer, discovery: `${issuer}/.well-known/openid-configuration` };
}

/// The redirect URIs typed one per line, without blanks or repeats.
export function parseRedirectUris(text: string): string[] {
  return [...new Set(text.split("\n").map((line) => line.trim()).filter(Boolean))];
}

/// Why a redirect URI cannot be saved, in the words the form shows. The
/// Platform checks the same rules.
export function redirectUriProblem(value: string): string | null {
  let url: URL;
  try { url = new URL(value); } catch { return `${value} is not a URL.`; }
  if (value.includes("#")) return `${value} must not contain a fragment.`;
  if (url.username || url.password) return `${value} must not contain credentials.`;
  const loopback = ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  if (url.protocol !== "https:" && !(url.protocol === "http:" && loopback)) return `${value} must use https, or http on localhost.`;
  return null;
}

/// Whether saving `next` signs everyone out of `app`: disabling it, reaching
/// more universes, or adding a redirect URI. A disabled app has no sign-ins.
export function signsEveryoneOut(app: OrganizationApp, next: { redirectUris?: string[]; universes?: AppUniverses; enabled?: boolean }): boolean {
  if (!app.enabled) return false;
  if (next.enabled === false) return true;
  if (next.redirectUris?.some((uri) => !app.redirectUris.includes(uri))) return true;
  if (!next.universes || app.universes.kind === "organization") return false;
  if (next.universes.kind === "organization") return true;
  const current = app.universes.universeIds;
  return next.universes.universeIds.some((id) => !current.includes(id));
}

/// What an app reaches, for its row and details.
export function universeScopeLabel(universes: AppUniverses): string {
  if (universes.kind === "organization") return "All universes in this organization";
  return universes.universeIds.length === 1 ? "1 universe" : `${universes.universeIds.length} universes`;
}

function useUniverseChoices(organizationId: string) {
  const universes = useUniverses();
  const choices = (universes.data ?? [])
    .filter((universe) => universe.organizationId === organizationId && universe.status !== "deleting")
    .map((universe) => ({ id: universe.lightspeedUniverseId, name: `${universe.name} · ${universe.handle}` }));
  return { choices, loading: universes.isPending, error: universes.error };
}

export interface AppDraft {
  name: string;
  redirectUris: string;
  scope: AppUniverses["kind"];
  universeIds: string[];
  tokenEndpointAuthMethod: TokenAuthMethod;
}

/// A universe's application signs people in to that universe only.
export const draftOf = (app?: OrganizationApp, lockedUniverseId?: string): AppDraft => ({
  name: app?.name ?? "",
  redirectUris: app?.redirectUris.join("\n") ?? "",
  scope: lockedUniverseId ? "selected" : app?.universes.kind ?? "selected",
  universeIds: lockedUniverseId ? [lockedUniverseId] : app?.universes.kind === "selected" ? app.universes.universeIds : [],
  tokenEndpointAuthMethod: app?.tokenEndpointAuthMethod ?? "client_secret_basic",
});

export function draftValues(draft: AppDraft) {
  const redirectUris = parseRedirectUris(draft.redirectUris);
  const universes: AppUniverses = draft.scope === "organization" ? { kind: "organization" } : { kind: "selected", universeIds: draft.universeIds };
  const problem = redirectUris.map(redirectUriProblem).find(Boolean)
    ?? (!redirectUris.length ? "Add at least one redirect URI." : null)
    ?? (universes.kind === "selected" && !universes.universeIds.length ? "Select at least one universe." : null);
  return { name: draft.name.trim(), redirectUris, universes, tokenEndpointAuthMethod: draft.tokenEndpointAuthMethod, problem };
}

/// `lockedUniverseId` keeps the universes fixed: an application published in
/// a universe gets an OAuth integration for that universe only.
export function AppFields({ organizationId, draft, onChange, autoFocus, lockedUniverseId }: {
  organizationId: string; draft: AppDraft; onChange: (draft: AppDraft) => void; autoFocus?: boolean;
  lockedUniverseId?: string;
}) {
  const id = useId();
  const universes = useUniverseChoices(organizationId);
  const set = (patch: Partial<AppDraft>) => onChange({ ...draft, ...patch });
  return (
    <>
      <Field>
        <FieldLabel htmlFor={`${id}-name`}>Name</FieldLabel>
        <Input id={`${id}-name`} value={draft.name} onChange={(event) => set({ name: event.target.value })} required maxLength={120} autoFocus={autoFocus} />
        <FieldDescription>People see it when they sign in.</FieldDescription>
      </Field>
      <Field>
        <FieldLabel htmlFor={`${id}-redirects`}>Redirect URIs</FieldLabel>
        <Textarea id={`${id}-redirects`} value={draft.redirectUris} onChange={(event) => set({ redirectUris: event.target.value })}
          placeholder="https://app.example.com/oauth/callback" required rows={3} className="font-mono text-xs" />
        <FieldDescription>One per line, matched exactly. Use https, or http on localhost.</FieldDescription>
      </Field>
      {lockedUniverseId ? (
        <p className="text-sm text-muted-foreground">
          It can call Lightspeed APIs only in this application's universe, with no more than the signed-in person's own access.
        </p>
      ) : <Field>
        <FieldLabel htmlFor={`${id}-universes`}>Universes</FieldLabel>
        <Select value={draft.scope} onValueChange={(value) => value !== null && set({ scope: value as AppUniverses["kind"] })}>
          <SelectTrigger id={`${id}-universes`} aria-label="Universe access"><SelectValue /></SelectTrigger>
          <SelectContent>
            <SelectItem value="selected">Selected universes</SelectItem>
            <SelectItem value="organization">All universes in this organization</SelectItem>
          </SelectContent>
        </Select>
        {draft.scope === "selected" && (
          <Checklist label="App universes" choices={withUnlisted(universes.choices, draft.universeIds)} selected={draft.universeIds}
            onChange={(universeIds) => set({ universeIds })}
            empty={universes.loading ? "Loading universes…" : "This organization has no universes."} />
        )}
        <FieldDescription>In these universes the app acts with the signed-in person's own access, never more.</FieldDescription>
        {universes.error && <p role="alert" className="text-sm text-destructive">Could not load universes: {universes.error.message}</p>}
      </Field>}
      <Field>
        <FieldLabel htmlFor={`${id}-auth`}>Token endpoint authentication</FieldLabel>
        <Select value={draft.tokenEndpointAuthMethod} onValueChange={(value) => value !== null && set({ tokenEndpointAuthMethod: value as TokenAuthMethod })}>
          <SelectTrigger id={`${id}-auth`} aria-label="Token endpoint authentication"><SelectValue /></SelectTrigger>
          <SelectContent>
            {(Object.keys(AUTH_METHOD_LABELS) as TokenAuthMethod[]).map((method) => <SelectItem key={method} value={method}>{AUTH_METHOD_LABELS[method]}</SelectItem>)}
          </SelectContent>
        </Select>
      </Field>
    </>
  );
}

/// A selected universe the caller cannot list still shows, by its id.
function withUnlisted(choices: { id: string; name: string }[], selected: string[]) {
  return [...choices, ...selected.filter((id) => !choices.some((choice) => choice.id === id)).map((id) => ({ id, name: id }))];
}

/// Registers an app; its secret follows once, in the secret dialog.
export function NewAppDialog({ organizationId, close, created }: {
  organizationId: string; close: () => void; created: (result: AppSecret) => void;
}) {
  const client = useQueryClient();
  const [draft, setDraft] = useState(() => draftOf());
  const [submitted, setSubmitted] = useState(false);
  const values = draftValues(draft);
  const create = useMutation({
    mutationFn: () => platformApi("platform/organizations/apps/create", {
      organizationId, name: values.name, redirectUris: values.redirectUris, universes: values.universes, tokenEndpointAuthMethod: values.tokenEndpointAuthMethod,
    }),
    onSuccess: async (result) => {
      created(result);
      await refreshApps(client, organizationId);
    },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    setSubmitted(true);
    if (!values.problem && values.name) create.mutate();
  };
  return (
    <Dialog open onOpenChange={(open) => { if (!open) close(); }}>
      <DialogContent className="max-h-[min(92dvh,800px)] overflow-y-auto sm:max-w-xl" showCloseButton={!create.isPending}>
        <DialogHeader>
          <DialogTitle>New OAuth integration</DialogTitle>
          <DialogDescription>
            OAuth client credentials for an app that calls Lightspeed APIs as the people who sign in to it, with no more
            than their own access, in the universes you choose. Private applications do not need one.
          </DialogDescription>
        </DialogHeader>
        <form className="grid gap-5" onSubmit={submit} aria-label="New OAuth integration">
          <AppFields organizationId={organizationId} draft={draft} onChange={setDraft} autoFocus />
          {submitted && values.problem && <p role="alert" className="text-sm text-destructive">{values.problem}</p>}
          {create.error && <p role="alert" className="text-sm text-destructive">{create.error.message}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" disabled={create.isPending} onClick={close}>Cancel</Button>
            <Button type="submit" disabled={create.isPending}>{create.isPending ? "Creating…" : "Create OAuth integration"}</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

/// The client secret, shown once, with everything an app developer needs
/// to connect.
export function AppSecretDialog({ secret, close }: { secret: AppSecret | null; close: () => void }) {
  const [copied, setCopied] = useState<"secret" | "all" | "failed" | null>(null);
  if (!secret) return null;
  const { app, clientSecret } = secret;
  const { issuer, discovery } = appIssuer();
  const details: [string, string][] = [
    ["Client ID", app.clientId],
    ["Client secret", clientSecret],
    ["Issuer", issuer],
    ["Discovery URL", discovery],
    ["Scopes", APP_SCOPES.join(" ")],
    ["Token endpoint authentication", app.tokenEndpointAuthMethod],
    ["Redirect URIs", app.redirectUris.join(" ")],
    ["PKCE", "S256, required"],
  ];
  const copy = async (text: string, what: "secret" | "all") => {
    try { await navigator.clipboard.writeText(text); setCopied(what); } catch { setCopied("failed"); }
  };
  return (
    <Dialog open onOpenChange={(open) => { if (!open) { setCopied(null); close(); } }}>
      <DialogContent className="max-h-[min(92dvh,800px)] overflow-y-auto sm:max-w-xl">
        <DialogHeader>
          <DialogTitle>Save the client secret</DialogTitle>
          <DialogDescription>Copy it now. It is shown only once and cannot be recovered. Store it in the app's secret store.</DialogDescription>
        </DialogHeader>
        <dl className="grid gap-3" role="status">
          {details.map(([label, value]) => (
            <div key={label} className="min-w-0">
              <dt className="text-xs font-medium text-muted-foreground">{label}</dt>
              <dd className={label === "Client secret" ? "mt-1 rounded-lg border bg-muted/40 p-2 font-mono text-xs break-all select-all" : "mt-1 font-mono text-xs break-all"}>{value}</dd>
            </div>
          ))}
        </dl>
        <p className="text-sm text-muted-foreground">The app must use the authorization code flow with PKCE (S256).</p>
        {copied === "failed" && <p role="alert" className="text-sm text-destructive">Could not copy. Select and copy it manually.</p>}
        <DialogFooter>
          <Button variant="outline" onClick={() => void copy(details.map(([label, value]) => `${label}: ${value}`).join("\n"), "all")}>
            {copied === "all" ? "Copied" : "Copy all"}
          </Button>
          <Button variant="outline" onClick={() => void copy(clientSecret, "secret")}>{copied === "secret" ? "Copied" : "Copy secret"}</Button>
          <Button onClick={() => { setCopied(null); close(); }}>Done</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function AppDetailsDialog({ organizationId, app, onOpenChange, onSecret, finalFocus }: {
  organizationId: string;
  app: OrganizationApp | null;
  onOpenChange: (open: boolean) => void;
  onSecret: (secret: AppSecret) => void;
  finalFocus?: RefObject<HTMLElement | null>;
}) {
  return (
    <ResourceDetailsDialog open={app !== null} onOpenChange={onOpenChange} finalFocus={finalFocus}
      title={app?.name ?? "App"} description="OAuth client credentials for an app that calls Lightspeed APIs.">
      {app && <AppDetails key={app.clientId} organizationId={organizationId} app={app} onSecret={onSecret} onDeleted={() => onOpenChange(false)} />}
    </ResourceDetailsDialog>
  );
}

/// An app's sign-in settings and controls. A universe's application keeps
/// its universe (`lockedUniverseId`); deleting the sign-in of a published
/// application keeps the application (`deleteDescription` says so).
export function AppDetails({ organizationId, app, onSecret, onDeleted, lockedUniverseId, deleteDescription }: {
  organizationId: string; app: OrganizationApp; onSecret: (secret: AppSecret) => void; onDeleted: () => void;
  lockedUniverseId?: string; deleteDescription?: string;
}) {
  const formId = useId();
  const client = useQueryClient();
  const refresh = () => refreshApps(client, organizationId);
  const { issuer, discovery } = appIssuer();
  const [draft, setDraft] = useState(() => draftOf(app, lockedUniverseId));
  const [submitted, setSubmitted] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const values = draftValues(draft);
  const saved = draftOf(app, lockedUniverseId);
  const dirty = values.name !== app.name || values.tokenEndpointAuthMethod !== app.tokenEndpointAuthMethod
    || values.redirectUris.join("\n") !== app.redirectUris.join("\n") || draft.scope !== saved.scope
    || (draft.scope === "selected" && [...draft.universeIds].sort().join() !== [...saved.universeIds].sort().join());
  const widens = dirty && signsEveryoneOut(app, values);
  const save = useMutation({
    mutationFn: () => platformApi("platform/organizations/apps/update", {
      organizationId, clientId: app.clientId, name: values.name, redirectUris: values.redirectUris, universes: values.universes, tokenEndpointAuthMethod: values.tokenEndpointAuthMethod,
    }),
    onSuccess: () => { setSubmitted(false); void refresh(); },
  });
  const setEnabled = useMutation({
    mutationFn: (enabled: boolean) => platformApi("platform/organizations/apps/update", { organizationId, clientId: app.clientId, enabled }),
    onSuccess: () => void refresh(),
  });
  const rotate = useMutation({
    mutationFn: () => platformApi("platform/organizations/apps/rotate-secret", { organizationId, clientId: app.clientId }),
    onSuccess: (result) => { onSecret(result); void refresh(); },
  });
  const remove = useMutation({
    mutationFn: () => platformApi("platform/organizations/apps/delete", { organizationId, clientId: app.clientId }),
    onSuccess: async () => { await refresh(); onDeleted(); },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    setSubmitted(true);
    if (!dirty || values.problem || !values.name) return;
    if (widens) setConfirming(true);
    else save.mutate();
  };
  return (
    <>
      <ResourceDetailsGrid>
        <ResourceDetail label="Client ID" mono>{app.clientId}</ResourceDetail>
        <ResourceDetail label="Status"><ResourceStatus status={appStatus(app)} /></ResourceDetail>
        <ResourceDetail label="Issuer" mono>{issuer}</ResourceDetail>
        <ResourceDetail label="Discovery URL" mono>{discovery}</ResourceDetail>
        <ResourceDetail label="Scopes" mono>{APP_SCOPES.join(" ")}</ResourceDetail>
        <ResourceDetail label="Created">{new Date(app.createdAt).toLocaleDateString()}</ResourceDetail>
      </ResourceDetailsGrid>
      <p className="text-sm text-muted-foreground">Apps use the authorization code flow with PKCE (S256), which is required.</p>
      <form id={formId} onSubmit={submit} className="grid gap-5" aria-label="App settings">
        <AppFields organizationId={organizationId} draft={draft} onChange={setDraft} lockedUniverseId={lockedUniverseId} />
        {widens && <p role="status" className="text-sm text-muted-foreground">{SIGN_OUT_WARNING}</p>}
        {submitted && values.problem && <p role="alert" className="text-sm text-destructive">{values.problem}</p>}
        {save.error && <p role="alert" className="text-sm text-destructive">{save.error.message}</p>}
      </form>
      <AlertDialog open={confirming} onOpenChange={setConfirming}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Save {app.name}?</AlertDialogTitle>
            <AlertDialogDescription>{SIGN_OUT_WARNING}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction onClick={() => { setConfirming(false); save.mutate(); }}>Save</AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      <ResourceActions>
        {[setEnabled.error, rotate.error, remove.error].filter(Boolean).map((error, index) => (
          <p key={index} role="alert" className="basis-full text-sm text-destructive">{error?.message}</p>
        ))}
        {app.enabled ? (
          <ConfirmDangerButton label="Disable" title={`Disable ${app.name}?`} pending={setEnabled.isPending}
            description={`${SIGN_OUT_WARNING} No one can sign in to it until you enable it again.`}
            onConfirm={() => setEnabled.mutate(false)} />
        ) : (
          <Button variant="outline" size="sm" disabled={setEnabled.isPending} onClick={() => setEnabled.mutate(true)}>Enable</Button>
        )}
        <ConfirmDangerButton label="Rotate secret" title={`Rotate the secret of ${app.name}?`} pending={rotate.isPending}
          description="The current secret stops working at once. Give the app the new one."
          onConfirm={() => rotate.mutate()} />
        <ConfirmDangerButton label="Delete" title={`Delete ${app.name}?`} pending={remove.isPending}
          description={deleteDescription ?? "No one can sign in to it any more, and everyone signed in to it is signed out. This cannot be undone."}
          onConfirm={() => remove.mutate()} />
        <SaveButton type="submit" form={formId} size="sm" className="ml-auto"
          dirty={dirty} saving={save.isPending} error={save.isError} />
      </ResourceActions>
    </>
  );
}
