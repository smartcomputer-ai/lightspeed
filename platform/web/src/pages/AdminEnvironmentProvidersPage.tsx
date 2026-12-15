import { ReadError } from "@/components/read-error";
import { useState, type FormEvent } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { AddIcon, DeleteIcon, EditIcon, LockedIcon, RemoveIcon } from "@/icons";
import type { DeploymentEnvironmentProviderView } from "@lightspeed-ai/sdk";
import type { EnvironmentProviderRuleInput, EnvironmentProviderRuleView } from "@lightspeed-ai/platform-shared";
import { platformApi } from "@/lib/platform-api";
import { sortVaultRules } from "@/lib/admin-vaults";
import { useDistributionFields } from "@/components/settings/distribution-fields";
import { ProviderSync, providerSyncInterval, refreshProviders, useProviderChange } from "@/components/settings/provider-distribution";
import { api } from "@/api";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from "@/components/ui/alert-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { LoadingNote, PageHeader } from "@/components/page";

type Provider = DeploymentEnvironmentProviderView;

export function AdminEnvironmentProvidersPage() {
  const queryClient = useQueryClient();
  const [registerOpen, setRegisterOpen] = useState(false);
  const [editing, setEditing] = useState<Provider | null>(null);
  const providers = useQuery({
    queryKey: ["admin-environment-providers"],
    queryFn: () => api<Provider[]>("GET", "/api/ui/admin/environment-providers"),
  });
  const distribution = useQuery({
    queryKey: ["environment-provider-rules"],
    queryFn: () => platformApi("platform/environment-providers/rules/list", {}),
    refetchInterval: ({ state }) => providerSyncInterval(state.data?.universes.map((u) => u.sync) ?? []),
  });
  const refresh = () => refreshProviders(queryClient);

  const removeProvider = useMutation({
    mutationFn: (providerId: string) =>
      api<Provider>("DELETE", `/api/ui/admin/environment-providers/${encodeURIComponent(providerId)}`),
    onSuccess: refresh,
  });

  const rows = (providers.data ?? [])
    .slice()
    .sort((a, b) => a.providerId.localeCompare(b.providerId));
  const universes = distribution.data?.universes ?? [];

  return (
    <>
      <PageHeader
        title="Environment providers"
        description="Required providers attach automatically. Universe owners can attach offered providers in Settings. Required rules take precedence when rules overlap."
        actions={
          <Button onClick={() => setRegisterOpen(true)}>
            <AddIcon data-icon="inline-start" />
            Register provider
          </Button>
        }
      />
      <ProviderDialog
        key={editing?.providerId ?? (registerOpen ? "new" : "closed")}
        provider={editing}
        open={registerOpen || editing !== null}
        onOpenChange={(open) => {
          if (!open) {
            setRegisterOpen(false);
            setEditing(null);
          }
        }}
        onSaved={refresh}
      />
      {providers.isLoading && <LoadingNote />}
      {providers.error && (
        <ReadError error={providers.error} loading={!providers.data} />
      )}
      {distribution.error && <ReadError error={distribution.error} loading={!distribution.data} prefix="Distribution unavailable" />}
      {universes.filter((u) => u.sync.status !== "synced").map((u) => (
        <p key={u.universeId} className="mb-3 text-sm"><strong>{u.handle}</strong> · <ProviderSync sync={u.sync} /></p>
      ))}
      {removeProvider.error && (
        <p className="mb-4 text-sm text-destructive">{removeProvider.error.message}</p>
      )}
      {providers.data && rows.length === 0 && (
        <p className="rounded-xl border border-dashed p-6 text-sm text-muted-foreground">
          No environment providers are registered. Register one to let universes
          provision environments.
        </p>
      )}
      <div className="grid gap-6">
        {rows.map((provider) => {
          const handles = universes.filter((u) => u.providerIds.includes(provider.providerId)).map((u) => u.handle).sort();
          const rules = distribution.data?.rules.filter((rule) => rule.providerId === provider.providerId) ?? [];
          return (
            <section key={provider.providerId} className="rounded-xl border">
              <div className="flex flex-wrap items-start justify-between gap-3 border-b px-4 py-3 md:px-5">
                <div className="min-w-0">
                  <div className="flex flex-wrap items-center gap-2">
                    <h2 className="text-sm font-semibold">
                      {provider.displayName ?? provider.providerId}
                    </h2>
                    <span className="font-mono text-xs text-muted-foreground">
                      {provider.providerId}
                    </span>
                    <Badge variant="outline">
                      {provider.hasCredential ? "credential" : "no credential"}
                    </Badge>
                  </div>
                  <p className="mt-1 truncate font-mono text-xs text-muted-foreground">
                    {provider.controllerEndpoint}
                  </p>
                  <p className="mt-1 truncate text-xs text-muted-foreground">
                    Data routes{" "}
                    <span className="font-mono">
                      {provider.effectiveDataRouteBase ?? "cannot be derived"}
                    </span>
                    {provider.dataRouteBase ? "" : " (derived)"}
                  </p>
                </div>
                <div className="flex flex-wrap items-center gap-2">
                  <Button variant="outline" size="sm" onClick={() => setEditing(provider)}>
                    <EditIcon data-icon="inline-start" />
                    Edit
                  </Button>
                  <AlertDialog>
                    <AlertDialogTrigger
                      render={
                        <Button
                          variant="destructive"
                          size="sm"
                          disabled={removeProvider.isPending}
                        />
                      }
                    >
                      <DeleteIcon />
                      Delete
                    </AlertDialogTrigger>
                    <AlertDialogContent className="max-h-[min(92dvh,800px)] overflow-y-auto">
                      <AlertDialogHeader>
                        <AlertDialogTitle>
                          Delete provider {provider.displayName ?? provider.providerId}?
                        </AlertDialogTitle>
                        <AlertDialogDescription>
                          Remove distribution rules and close open environments on this provider before deleting it.
                          Deleting the registration does not destroy provider machines.
                        </AlertDialogDescription>
                      </AlertDialogHeader>
                      <AlertDialogFooter>
                        <AlertDialogCancel>Cancel</AlertDialogCancel>
                        <AlertDialogAction
                          className="bg-destructive text-white hover:bg-destructive/90"
                          onClick={() => removeProvider.mutate(provider.providerId)}
                        >
                          Delete provider
                        </AlertDialogAction>
                      </AlertDialogFooter>
                    </AlertDialogContent>
                  </AlertDialog>
                </div>
              </div>
              {distribution.isLoading && <LoadingNote />}
              {distribution.data && <ProviderRules providerId={provider.providerId} rules={rules} handles={handles} stale={distribution.isError} />}
            </section>
          );
        })}
      </div>
    </>
  );
}

function ruleInput(rule: EnvironmentProviderRuleView): EnvironmentProviderRuleInput {
  return {
    scope: rule.scope,
    mode: rule.mode,
    ...(rule.organizationId ? { organization: rule.organizationId } : {}),
  };
}

function ProviderRules({ providerId, rules, handles, stale }: {
  providerId: string;
  rules: EnvironmentProviderRuleView[];
  handles: string[];
  stale: boolean;
}) {
  const { fields, scope, mode, organizationId, setOrganizationId, organizations, target, matches } = useDistributionFields("offered");
  const save = useProviderChange((next: EnvironmentProviderRuleInput[], dryRun) =>
    platformApi("platform/environment-providers/rules/put", { providerId, rules: next, dryRun }),
    () => setOrganizationId(""));
  const current = sortVaultRules(rules);
  const existing = current.find(matches);
  const disabled = save.pending || stale;
  const ready = (scope !== "organization" || organizationId !== "") && existing?.mode !== mode;
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (disabled || !ready) return;
    save.submit([...current.filter((r) => !matches(r)).map(ruleInput), {
      scope, mode, ...(scope === "organization" ? { organization: organizationId } : {}),
    }]);
  };
  return (
    <div className="grid gap-3 px-4 py-4 md:px-5">
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <h3 className="text-sm font-medium">Distribution</h3>
        <span className="break-all text-sm text-muted-foreground">
          {handles.length ? `Attached to ${handles.length === 1 ? "1 universe" : `${handles.length} universes`} · ${handles.join(", ")}` : "No universes attached"}
        </span>
      </div>
      {current.length > 0 && (
        <ul aria-label="Distribution rules" className="divide-y rounded-lg border">
          {current.map((rule) => (
            <li key={`${rule.scope}/${rule.organizationId ?? ""}`} className="flex flex-wrap items-center gap-2 px-3 py-2 text-sm">
              <span className="min-w-0 flex-1 truncate font-medium">{target(rule)}</span>
              {rule.mode === "required" && <LockedIcon aria-hidden="true" className="size-3.5" />}
              {rule.mode === "required" ? "Required" : "Offered"}
              <Button variant="ghost" size="icon-sm" className="text-destructive" aria-label={`Remove the rule for ${target(rule)}`}
                disabled={disabled} onClick={() => save.submit(current.filter((r) => r !== rule).map(ruleInput))}>
                <RemoveIcon />
              </Button>
            </li>
          ))}
        </ul>
      )}
      <form className="flex flex-wrap items-end gap-3" onSubmit={submit}>
        {fields}
        <Button type="submit" variant="outline" disabled={disabled || !ready}>
          {save.pending ? "Saving…" : existing ? "Update rule" : "Add rule"}
        </Button>
      </form>
      {organizations.error && scope === "organization" && <p role="alert" className="text-sm text-destructive">{organizations.error.message}</p>}
      {save.feedback}
    </div>
  );
}

/// Register a provider, or edit one when `provider` is set. The credential
/// is write-only and optional: empty keeps the stored one.
function ProviderDialog({
  provider,
  open,
  onOpenChange,
  onSaved,
}: {
  provider: Provider | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onSaved: () => void;
}) {
  const [providerId, setProviderId] = useState(provider?.providerId ?? "");
  const [displayName, setDisplayName] = useState(provider?.displayName ?? "");
  const [endpoint, setEndpoint] = useState(provider?.controllerEndpoint ?? "");
  const [dataRouteBase, setDataRouteBase] = useState(provider?.dataRouteBase ?? "");
  const [credential, setCredential] = useState("");
  const [clearCredential, setClearCredential] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const editing = provider !== null;

  const save = useMutation({
    mutationFn: () =>
      api<Provider>("PUT", `/api/ui/admin/environment-providers/${encodeURIComponent(providerId.trim())}`, {
        ...(displayName.trim() ? { displayName: displayName.trim() } : {}),
        controllerEndpoint: endpoint.trim(),
        ...(dataRouteBase.trim() ? { dataRouteBase: dataRouteBase.trim() } : {}),
        ...(credential ? { credential } : {}),
        ...(clearCredential ? { clearCredential: true } : {}),
      }),
    onSuccess: () => {
      onOpenChange(false);
      onSaved();
    },
    onError: (err) => setError(err.message),
  });

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!providerId.trim()) return setError("a provider id is required");
    if (!endpoint.trim()) return setError("a controller endpoint is required");
    if (!/^(wss?:\/\/|unix:\/\/\/)\S+$/.test(endpoint.trim())) {
      return setError("the controller endpoint must be a ws://, wss:// or unix:// URL");
    }
    if (dataRouteBase.trim() && !/^wss?:\/\/\S+$/.test(dataRouteBase.trim())) {
      return setError("the data route base must be a ws:// or wss:// URL");
    }
    if (endpoint.trim().startsWith("unix://") && !dataRouteBase.trim()) {
      return setError("a unix:// controller needs a data route base");
    }
    save.mutate();
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[min(92dvh,800px)] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>
            {editing ? `Edit ${provider.displayName ?? provider.providerId}` : "Register environment provider"}
          </DialogTitle>
          <DialogDescription>
            Records how Lightspeed reaches the provider's controller and data routes, and the
            optional bearer credential it presents there. Manage access separately with distribution rules.
          </DialogDescription>
        </DialogHeader>
        <form onSubmit={submit} className="grid gap-4">
          <Field>
            <FieldLabel htmlFor="provider-id">Provider id</FieldLabel>
            <Input
              id="provider-id"
              value={providerId}
              onChange={(e) => setProviderId(e.target.value)}
              placeholder="incus-hz02"
              disabled={editing}
              autoFocus={!editing}
            />
            <FieldDescription className="text-xs">
              Profiles reference this deployment-wide identifier.
            </FieldDescription>
          </Field>
          <Field>
            <FieldLabel htmlFor="provider-name">Display name (optional)</FieldLabel>
            <Input
              id="provider-name"
              value={displayName}
              onChange={(e) => setDisplayName(e.target.value)}
              placeholder="Incus on hz02"
            />
          </Field>
          <Field>
            <FieldLabel htmlFor="provider-endpoint">Controller endpoint</FieldLabel>
            <Input
              id="provider-endpoint"
              value={endpoint}
              onChange={(e) => setEndpoint(e.target.value)}
              placeholder="wss://provider.internal:19090/control"
            />
          </Field>
          <Field>
            <FieldLabel htmlFor="provider-data-route-base">Data route base (optional)</FieldLabel>
            <Input
              id="provider-data-route-base"
              value={dataRouteBase}
              onChange={(e) => setDataRouteBase(e.target.value)}
              placeholder={derivedDataRouteBase(endpoint) ?? "wss://provider.internal:19090/routes"}
            />
            <FieldDescription className="text-xs">
              {editing && provider.effectiveDataRouteBase
                ? <>Lightspeed dials <span className="font-mono">{provider.effectiveDataRouteBase}</span>. </>
                : null}
              Empty derives it from the controller endpoint's origin plus{" "}
              <span className="font-mono">/routes</span>; a unix:// controller needs one.
            </FieldDescription>
          </Field>
          <Field>
            <FieldLabel htmlFor="provider-credential">Credential (optional)</FieldLabel>
            <Input
              id="provider-credential"
              type="password"
              autoComplete="off"
              value={credential}
              disabled={clearCredential}
              onChange={(e) => setCredential(e.target.value)}
              placeholder={editing && provider.hasCredential ? "Unchanged" : "None"}
            />
            <FieldDescription className="text-xs">
              Lightspeed never displays the bearer secret after you save it. Without a secret,
              Lightspeed sends no Authorization header.
            </FieldDescription>
            {editing && provider.hasCredential && (
              <label className="flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  checked={clearCredential}
                  onChange={(event) => {
                    setClearCredential(event.target.checked);
                    if (event.target.checked) setCredential("");
                  }}
                />
                Remove the stored credential
              </label>
            )}
          </Field>
          {error && <p className="text-sm text-destructive">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" disabled={save.isPending}>
              {save.isPending ? "Saving…" : editing ? "Save" : "Register"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

/// The base Lightspeed derives from a ws:// or wss:// controller endpoint.
function derivedDataRouteBase(endpoint: string): string | null {
  const match = /^(wss?:\/\/[^/\s]+)/.exec(endpoint.trim());
  return match ? `${match[1]}/routes` : null;
}
