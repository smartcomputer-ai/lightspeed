import { useRef, useState, type FormEvent } from "react";
import { Link, useNavigate, useParams } from "react-router-dom";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api, type GitHubIntegration, type SecretCredential, type SecretProvider, type Vault } from "@/api";
import type { VaultRuleInput, VaultRuleMode, VaultRuleScope, VaultRuleView } from "@lightspeed-ai/platform-shared";
import { AddIcon, BackIcon, CredentialIcon, LockedIcon, RemoveIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardFooter, CardHeader, CardTitle } from "@/components/ui/card";
import { Field, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { TableCell } from "@/components/ui/table";
import { ConfirmDangerButton } from "@/components/confirm-danger-button";
import { EmptyState, LoadingNote, PageHeader, SectionHeader, ShowHiddenToggle } from "@/components/page";
import { ReadError } from "@/components/read-error";
import {
  ResourceActions,
  ResourceDetail,
  ResourceDetailsDialog,
  ResourceDetailsGrid,
} from "@/components/resource-details-dialog";
import { ResourceIdentityCell, ResourceRow, ResourceStatus, ResourceTable, ResourceValue } from "@/components/resource-table";
import { AddModelProviderDialog } from "@/components/models/add-model-provider-dialog";
import { ModelProviderDetailsDialog } from "@/components/models/model-provider-details-dialog";
import { ModelProviderList } from "@/components/models/model-provider-list";
import { GitHubAppList } from "@/components/credentials/github-app-list";
import { connectedModelProviders } from "@/components/models/use-model-providers";
import {
  PasteCredentialDialog,
  ReplaceValueDialog,
  isReplaceable,
  valueActionLabel,
} from "@/components/credentials/credential-dialogs";
import {
  adminVaultPath,
  adminVaultsPath,
  invalidateVaultReach,
  sortVaultRules,
  usePutVaultRules,
  useVaultRules,
  vaultChangesSummary,
  vaultHandleSchema,
  vaultRuleInput,
  VAULT_HANDLE_MAX_LENGTH,
} from "@/lib/admin-vaults";
import { headerCredentialsRequest, revokeCredential, vaultStore, type CredentialStore } from "@/lib/credential-store";
import { credentialName, credentialNeedsValue } from "@/lib/credential-value";
import { resourceTimestamp, type ResourceStatusInfo } from "@/lib/resource-status";
import { useDocumentTitle } from "@/lib/document-title";
import { useOrganizations } from "@/lib/platform-api";
import { vaultName } from "@/lib/vaults";

/// One shared vault, for Platform Admins: the model providers and
/// credentials it hands to the universes that use it, where it applies, and
/// its own settings.
export function AdminVaultPage() {
  const { vault: reference = "" } = useParams();
  const vault = useQuery({
    queryKey: ["admin-vault", reference],
    queryFn: () => api<Vault>("GET", `/api/ui/admin/vaults/${encodeURIComponent(reference)}`),
  });
  useDocumentTitle(vault.data ? [vaultName(vault.data)] : []);
  return (
    <>
      <Link to={adminVaultsPath} className="mb-3 inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
        <BackIcon aria-hidden="true" className="size-3.5" />
        Vaults
      </Link>
      {vault.isLoading && <LoadingNote />}
      {vault.error && <ReadError error={vault.error} loading={!vault.data} prefix="Vault unavailable" />}
      {vault.data && <VaultDetails key={vault.data.vaultId} vault={vault.data} />}
    </>
  );
}

function VaultDetails({ vault }: { vault: Vault }) {
  // Addressed by id, which a rename leaves alone.
  const store = vaultStore(vault.vaultId);
  return (
    <>
      <PageHeader
        title={vaultName(vault)}
        description={`${vault.handle} · used by ${vault.universes === 1 ? "1 universe" : `${vault.universes} universes`}. Changes apply to every universe that uses this vault from its next request.`}
      />
      <div className="grid gap-10">
        <VaultProviders store={store} vaultId={vault.vaultId} />
        <VaultCredentials store={store} />
        <VaultGitHubApps vaultId={vault.vaultId} />
        <VaultRules vaultId={vault.vaultId} />
        <section className="grid gap-6">
          <SectionHeader title="Settings" />
          <RenameCard key={`${vault.handle}/${vault.displayName ?? ""}`} vault={vault} />
          <DeleteCard vault={vault} />
        </section>
      </div>
    </>
  );
}

function VaultProviders({ store, vaultId }: { store: CredentialStore; vaultId: string }) {
  const client = useQueryClient();
  const providers = useQuery({
    queryKey: ["admin-vault-providers", vaultId],
    queryFn: () => api<SecretProvider[]>("GET", `/api/ui/admin/vaults/${encodeURIComponent(vaultId)}/providers`),
  });
  const [addOpen, setAddOpen] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const detailsTriggerRef = useRef<HTMLElement | null>(null);
  const connected = connectedModelProviders(providers.data && { providers: providers.data, credentials: [] });
  const current = connected.find((provider) => provider.id === selectedId) ?? null;
  const invalidate = () => void client.invalidateQueries({ queryKey: ["admin-vault-providers", vaultId] });
  return (
    <section>
      <SectionHeader
        title="Model providers"
        description="A universe that uses this vault calls models through these, unless it has a provider of its own with the same ID."
        actions={
          <Button size="sm" onClick={() => setAddOpen(true)}>
            <AddIcon data-icon="inline-start" />
            Add provider
          </Button>
        }
      />
      {providers.isLoading && <LoadingNote />}
      {providers.error && <ReadError error={providers.error} loading={!providers.data} prefix="Model providers unavailable" />}
      <ModelProviderList providers={connected} showEmpty={providers.data !== undefined && !providers.error}
        onSelect={(provider, trigger) => {
          detailsTriggerRef.current = trigger;
          setSelectedId(provider.id);
        }} />
      <AddModelProviderDialog store={store} connected={connected} open={addOpen} onOpenChange={setAddOpen} onAdded={invalidate} />
      <ModelProviderDetailsDialog store={store} provider={current} finalFocus={detailsTriggerRef}
        onOpenChange={(open) => { if (!open) setSelectedId(null); }} onChanged={invalidate} />
    </section>
  );
}

function VaultGitHubApps({ vaultId }: { vaultId: string }) {
  const github = useQuery({
    queryKey: ["admin-vault-github", vaultId],
    queryFn: () => api<GitHubIntegration>("GET", `/api/ui/admin/vaults/${encodeURIComponent(vaultId)}/github`),
  });
  if (github.error) return <ReadError error={github.error} loading={!github.data} prefix="GitHub Apps unavailable" />;
  return <GitHubAppList integration={github.data} />;
}

function credentialStatus(credential: SecretCredential): ResourceStatusInfo {
  if (credential.status === "revoked") return { label: "Revoked", tone: "neutral" };
  if (credentialNeedsValue(credential)) return { label: "No value yet", tone: "warning", description: "Fails until a value is set" };
  if (credential.status === "active") return { label: "Active", tone: "positive" };
  return { label: credential.status === "needsReauth" ? "Needs sign-in" : "Failed", tone: "danger" };
}

function VaultCredentials({ store }: { store: CredentialStore }) {
  const client = useQueryClient();
  // The same list the provider forms offer for endpoint headers.
  const { queryKey, path } = headerCredentialsRequest(store);
  const credentials = useQuery({ queryKey, queryFn: () => api<SecretCredential[]>("GET", path) });
  const [addOpen, setAddOpen] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [replacing, setReplacing] = useState<SecretCredential | null>(null);
  const [showRevoked, setShowRevoked] = useState(false);
  const detailsTriggerRef = useRef<HTMLElement | null>(null);
  const invalidate = () => void client.invalidateQueries({ queryKey });
  const revoke = useMutation({
    mutationFn: (credentialId: string) => revokeCredential(store, credentialId),
    onSuccess: () => {
      invalidate();
      setSelectedId(null);
    },
  });
  const all = (credentials.data ?? []).slice().sort((left, right) => credentialName(left).localeCompare(credentialName(right)));
  const revokedCount = all.filter((credential) => credential.status === "revoked").length;
  const rows = showRevoked ? all : all.filter((credential) => credential.status !== "revoked");
  const selected = all.find((credential) => credential.credentialId === selectedId);
  return (
    <section>
      <SectionHeader
        title="Credentials"
        description="Tokens that MCP servers and environments of the universes using this vault can refer to. Values are never shown again."
        actions={
          <Button size="sm" onClick={() => setAddOpen(true)}>
            <AddIcon data-icon="inline-start" />
            Add credential
          </Button>
        }
      />
      {credentials.isLoading && <LoadingNote />}
      {credentials.error && <ReadError error={credentials.error} loading={!credentials.data} prefix="Credentials unavailable" />}
      {credentials.data && all.length === 0 && (
        <EmptyState icon={CredentialIcon} title="No credentials yet">
          Add a token here once, and every universe that uses this vault can refer to it.
        </EmptyState>
      )}
      {rows.length > 0 && (
        <ResourceTable label="Vault credentials" columns={["Credential", "Allowed URL", "Exposure", "Status"]}>
          {rows.map((credential) => (
            <ResourceRow key={credential.credentialId} name={credentialName(credential)} onOpen={(trigger) => {
              detailsTriggerRef.current = trigger;
              revoke.reset();
              setSelectedId(credential.credentialId);
            }}>
              <ResourceIdentityCell name={credentialName(credential)} subtitle={credential.credentialId} mono />
              <TableCell className="hidden max-w-64 sm:table-cell">
                <ResourceValue mono={Boolean(credential.audience)}>{credential.audience ?? "Any"}</ResourceValue>
              </TableCell>
              <TableCell className="hidden sm:table-cell"><ResourceValue>{exposureLabel(credential)}</ResourceValue></TableCell>
              <TableCell><ResourceStatus status={credentialStatus(credential)} /></TableCell>
            </ResourceRow>
          ))}
        </ResourceTable>
      )}
      {credentials.data && all.length > 0 && rows.length === 0 && (
        <p className="text-sm text-muted-foreground">Every credential here is revoked.</p>
      )}
      <div className="mt-3">
        <ShowHiddenToggle label="Show revoked credentials" count={revokedCount} checked={showRevoked} onCheckedChange={setShowRevoked} />
      </div>
      <ResourceDetailsDialog open={selected !== undefined} onOpenChange={(open) => { if (!open) setSelectedId(null); }}
        title={selected ? credentialName(selected) : "Credential"} description="A token shared through this vault."
        finalFocus={detailsTriggerRef}>
        {selected && (
          <>
            <ResourceDetailsGrid>
              <ResourceDetail label="Credential ID" mono>{selected.credentialId}</ResourceDetail>
              <ResourceDetail label="Status"><ResourceStatus status={credentialStatus(selected)} /></ResourceDetail>
              <ResourceDetail label="Exposure">{exposureLabel(selected)}</ResourceDetail>
              <ResourceDetail label="Allowed URL" mono={Boolean(selected.audience)}>{selected.audience ?? "Any"}</ResourceDetail>
              <ResourceDetail label="Created">{resourceTimestamp(selected.createdAtMs)}</ResourceDetail>
              <ResourceDetail label="Updated">{resourceTimestamp(selected.updatedAtMs)}</ResourceDetail>
            </ResourceDetailsGrid>
            {revoke.error && <p role="alert" className="text-sm text-destructive">{revoke.error.message}</p>}
            {selected.status !== "revoked" && (
              <ResourceActions>
                <ConfirmDangerButton
                  label="Revoke credential"
                  title="Revoke this credential?"
                  description={<>Every universe that uses <span className="font-mono text-xs">{selected.credentialId}</span> from this vault stops receiving its token. This cannot be undone.</>}
                  pending={revoke.isPending}
                  onConfirm={() => revoke.mutate(selected.credentialId)}
                />
                {isReplaceable(selected) && (
                  <Button className="ml-auto" size="sm" onClick={() => setReplacing(selected)}>{valueActionLabel(selected)}</Button>
                )}
              </ResourceActions>
            )}
          </>
        )}
      </ResourceDetailsDialog>
      <PasteCredentialDialog store={store} open={addOpen} onOpenChange={setAddOpen} onCreated={invalidate} existingCredentials={all} />
      <ReplaceValueDialog key={replacing?.credentialId ?? "closed"} store={store} credential={replacing}
        onOpenChange={(open) => { if (!open) setReplacing(null); }} onReplaced={invalidate} />
    </section>
  );
}

function exposureLabel(credential: SecretCredential): string {
  return credential.exposure === "retrievable" ? "Retrievable by environments" : "Stays inside Lightspeed";
}

const SCOPES: { value: VaultRuleScope; label: string }[] = [
  { value: "deployment", label: "All universes" },
  { value: "organization", label: "One organization" },
  { value: "personalOrganizations", label: "Personal organizations" },
];
const MODES: { value: VaultRuleMode; label: string }[] = [
  { value: "required", label: "Required" },
  { value: "offered", label: "Offered" },
];
const sameTarget = (rule: VaultRuleView, scope: VaultRuleScope, organizationId: string) =>
  rule.scope === scope && (scope !== "organization" || rule.organizationId === organizationId);

/// Where the vault applies. Each change puts every rule at once, and the
/// Platform attaches or detaches the vault in the universes it reaches; a
/// change that would take away something a universe still uses is refused,
/// naming the universes.
function VaultRules({ vaultId }: { vaultId: string }) {
  const rules = useVaultRules(vaultId);
  const organizations = useOrganizations();
  const save = usePutVaultRules(vaultId);
  const [scope, setScope] = useState<VaultRuleScope>("deployment");
  const [organizationId, setOrganizationId] = useState("");
  const [mode, setMode] = useState<VaultRuleMode>("required");
  const [position, setPosition] = useState("");
  const current = sortVaultRules(rules.data ?? []);
  const organizationOptions = (organizations.data?.organizations ?? []).slice()
    .sort((left, right) => Number(left.personal) - Number(right.personal) || left.name.localeCompare(right.name));
  const organizationName = (rule: VaultRuleView) => {
    const organization = organizationOptions.find((entry) => entry.id === rule.organizationId);
    if (!organization) return rule.organizationHandle ?? rule.organizationId ?? "an organization";
    return organization.personal ? `${organization.name} (personal)` : organization.name;
  };
  const target = (rule: VaultRuleView) => rule.scope === "organization"
    ? organizationName(rule)
    : SCOPES.find((entry) => entry.value === rule.scope)!.label;
  const parsedPosition = position.trim() === "" ? undefined : Number(position);
  // Only a required rule has a position; the field is hidden otherwise.
  const positionValid = mode !== "required" || parsedPosition === undefined
    || (Number.isInteger(parsedPosition) && parsedPosition >= 0 && parsedPosition <= 1000);
  const ready = (scope !== "organization" || organizationId !== "") && positionValid;
  const existing = current.find((rule) => sameTarget(rule, scope, organizationId));
  // Updating a required rule without a new position keeps its position.
  const keptPosition = existing?.mode === "required" ? existing.position : undefined;
  const put = (next: VaultRuleInput[], reset?: boolean) => save.mutate(next, {
    onSuccess: () => {
      if (!reset) return;
      setOrganizationId("");
      setPosition("");
    },
  });
  const add = (event: FormEvent) => {
    event.preventDefault();
    if (!ready) return;
    const rule: VaultRuleInput = {
      scope,
      ...(scope === "organization" ? { organization: organizationId } : {}),
      mode,
      ...(mode === "required" && (parsedPosition ?? keptPosition) !== undefined ? { position: parsedPosition ?? keptPosition } : {}),
    };
    put([...current.filter((entry) => !sameTarget(entry, scope, organizationId)).map(vaultRuleInput), rule], true);
  };
  return (
    <section>
      <SectionHeader
        title="Where it applies"
        description="A required vault is attached to every universe a rule reaches and locked there. An offered vault is listed in those universes' settings for their admins to choose. Where rules overlap, required wins."
      />
      {rules.isLoading && <LoadingNote />}
      {rules.error && <ReadError error={rules.error} loading={!rules.data} prefix="Rules unavailable" />}
      {rules.data && (
        <Card>
          <CardContent className="grid gap-4">
            {current.length === 0 ? (
              <p className="text-sm text-muted-foreground">No rule yet: no universe uses this vault.</p>
            ) : (
              <ul aria-label="Rules" className="divide-y rounded-lg border">
                {current.map((rule) => (
                  <li key={`${rule.scope}/${rule.organizationId ?? ""}`} className="flex flex-wrap items-center gap-2 px-3 py-2">
                    <span className="min-w-0 flex-1 truncate text-sm font-medium">{target(rule)}</span>
                    <span className="flex items-center gap-1.5 text-sm text-muted-foreground">
                      {rule.mode === "required" && <LockedIcon aria-hidden="true" className="size-3.5 shrink-0" />}
                      {rule.mode === "required" ? `Required · position ${rule.position}` : "Offered"}
                    </span>
                    <Button variant="ghost" size="icon-sm" className="text-destructive" aria-label={`Remove the rule for ${target(rule)}`}
                      disabled={save.isPending}
                      onClick={() => put(current.filter((entry) => entry !== rule).map(vaultRuleInput))}>
                      <RemoveIcon />
                    </Button>
                  </li>
                ))}
              </ul>
            )}
            <form onSubmit={add} className="flex flex-wrap items-end gap-3">
              <Field className="w-48">
                <FieldLabel>Applies to</FieldLabel>
                <Select value={scope} onValueChange={(value) => setScope(value as VaultRuleScope)}>
                  <SelectTrigger aria-label="Applies to"><SelectValue /></SelectTrigger>
                  <SelectContent>
                    {SCOPES.map((entry) => <SelectItem key={entry.value} value={entry.value}>{entry.label}</SelectItem>)}
                  </SelectContent>
                </Select>
              </Field>
              {scope === "organization" && (
                <Field className="min-w-48 flex-1">
                  <FieldLabel>Organization</FieldLabel>
                  <Select value={organizationId || "none"} onValueChange={(value) => setOrganizationId(value === "none" || !value ? "" : value as string)}>
                    <SelectTrigger aria-label="Organization"><SelectValue /></SelectTrigger>
                    <SelectContent>
                      <SelectItem value="none">Choose an organization</SelectItem>
                      {organizationOptions.map((organization) => (
                        <SelectItem key={organization.id} value={organization.id}>
                          {organization.personal ? `${organization.name} (personal)` : organization.name}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </Field>
              )}
              <Field className="w-36">
                <FieldLabel>Mode</FieldLabel>
                <Select value={mode} onValueChange={(value) => setMode(value as VaultRuleMode)}>
                  <SelectTrigger aria-label="Mode"><SelectValue /></SelectTrigger>
                  <SelectContent>
                    {MODES.map((entry) => <SelectItem key={entry.value} value={entry.value}>{entry.label}</SelectItem>)}
                  </SelectContent>
                </Select>
              </Field>
              {mode === "required" && (
                <Field className="w-36">
                  <FieldLabel htmlFor="vault-rule-position">Position (optional)</FieldLabel>
                  <Input id="vault-rule-position" type="number" min={0} max={1000} step={1} value={position}
                    onChange={(event) => setPosition(event.target.value)} placeholder={String(keptPosition ?? 0)} />
                </Field>
              )}
              <Button type="submit" variant="outline" disabled={!ready || save.isPending}>
                <AddIcon data-icon="inline-start" />
                {existing ? "Update rule" : "Add rule"}
              </Button>
            </form>
            {mode === "required" && (
              <p className="text-sm text-muted-foreground">
                The position orders required vaults of the same reach in a universe's list: lower first.
              </p>
            )}
            {organizations.error && scope === "organization" && (
              <p role="alert" className="text-sm text-destructive">{organizations.error.message}</p>
            )}
            {save.error && <p role="alert" className="text-sm text-destructive">{save.error.message}</p>}
            {save.data && !save.error && (
              <p role="status" className="text-sm text-muted-foreground">{vaultChangesSummary(vaultId, save.data.changes)}</p>
            )}
          </CardContent>
        </Card>
      )}
    </section>
  );
}

function RenameCard({ vault }: { vault: Vault }) {
  const client = useQueryClient();
  const navigate = useNavigate();
  const [displayName, setDisplayName] = useState(vault.displayName ?? "");
  const [handle, setHandle] = useState(vault.handle);
  const name = displayName.trim();
  const nextHandle = handle.trim();
  const valid = vaultHandleSchema.safeParse(nextHandle).success;
  // A display name can be changed but not cleared.
  const changes = {
    ...(name && name !== (vault.displayName ?? "") ? { displayName: name } : {}),
    ...(nextHandle !== vault.handle ? { handle: nextHandle } : {}),
  };
  const dirty = Object.keys(changes).length > 0;
  const save = useMutation({
    mutationFn: () => api<Vault>("PUT", `/api/ui/admin/vaults/${encodeURIComponent(vault.vaultId)}`, changes),
    onSuccess: async (updated) => {
      client.setQueryData(["admin-vault", updated.handle], updated);
      await client.invalidateQueries({ queryKey: ["admin-vaults"] });
      if (updated.handle !== vault.handle) navigate(adminVaultPath(updated.handle), { replace: true });
      else await client.invalidateQueries({ queryKey: ["admin-vault", vault.handle] });
    },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (dirty && valid) save.mutate();
  };
  return (
    <Card>
      <CardHeader>
        <CardTitle>Name and handle</CardTitle>
        <CardDescription>
          The name is what universes see beside anything shared from this vault. The handle is its unique name on this
          deployment: lowercase letters, digits and hyphens.
        </CardDescription>
      </CardHeader>
      <CardContent>
        <form onSubmit={submit} className="flex max-w-2xl flex-wrap items-end gap-3">
          <Field className="min-w-48 flex-1">
            <FieldLabel htmlFor="vault-name">Display name</FieldLabel>
            <Input id="vault-name" value={displayName} onChange={(event) => setDisplayName(event.target.value)} maxLength={200} />
          </Field>
          <Field className="min-w-48 flex-1">
            <FieldLabel htmlFor="vault-handle">Handle</FieldLabel>
            <Input id="vault-handle" value={handle} onChange={(event) => setHandle(event.target.value)}
              maxLength={VAULT_HANDLE_MAX_LENGTH} className="font-mono" required />
          </Field>
          <Button type="submit" disabled={save.isPending || !dirty || !valid}>
            {save.isPending ? "Saving…" : "Save"}
          </Button>
        </form>
        {save.error && <p role="alert" className="mt-2 text-sm text-destructive">{save.error.message}</p>}
      </CardContent>
    </Card>
  );
}

function DeleteCard({ vault }: { vault: Vault }) {
  const client = useQueryClient();
  const navigate = useNavigate();
  const remove = useMutation({
    mutationFn: () => api("DELETE", `/api/ui/admin/vaults/${encodeURIComponent(vault.vaultId)}`),
    onSuccess: async () => {
      // Deleting detaches the vault from every universe. Nothing is refetched
      // while this page still shows the deleted vault; each view refetches
      // when it is next shown.
      client.setQueryData<Vault[]>(["admin-vaults"], (vaults) => vaults?.filter((entry) => entry.vaultId !== vault.vaultId));
      await invalidateVaultReach(client, "none");
      navigate(adminVaultsPath);
    },
  });
  return (
    <Card className="border-destructive/40">
      <CardHeader>
        <CardTitle className="text-destructive">Delete vault</CardTitle>
        <CardDescription>
          Deletes the vault with its model providers and credentials, removes its rules and detaches it from every
          universe. Refused while a universe still uses something from it; the refusal names the universes.
        </CardDescription>
      </CardHeader>
      <CardFooter className="flex flex-wrap items-center gap-3">
        <ConfirmDangerButton
          label="Delete vault"
          title={`Delete ${vaultName(vault)}?`}
          description="Its model providers, credentials and rules are deleted with it, and no universe uses it any more. This cannot be undone."
          pending={remove.isPending}
          onConfirm={() => remove.mutate()}
        />
        {remove.error && <p role="alert" className="basis-full text-sm text-destructive">{remove.error.message}</p>}
      </CardFooter>
    </Card>
  );
}
