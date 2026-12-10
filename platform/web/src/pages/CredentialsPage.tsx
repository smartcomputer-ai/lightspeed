import { useActionPermissions } from "@/lib/permissions";
import { ReadError } from "@/components/read-error";
import { useRef, useState } from "react";
import { Link } from "react-router-dom";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { AddIcon, CredentialIcon, RotateSecretIcon } from "@/icons";
import {
  api,
  type GitHubIntegration,
  type McpServer,
  type SecretCredential,
  type SecretsInventory,
} from "@/api";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { TableCell } from "@/components/ui/table";
import { ConfirmDangerButton } from "@/components/confirm-danger-button";
import { ResourceActions, ResourceDetail, ResourceDetailsDialog, ResourceDetailsGrid } from "@/components/resource-details-dialog";
import { ResourceIdentityCell, ResourceRow, ResourceTable } from "@/components/resource-table";
import { EmptyState, LoadingNote, PageHeader, ShowHiddenToggle, UniverseNotFound } from "@/components/page";
import { GitHubAppList } from "@/components/credentials/github-app-list";
import { useActiveUniverse } from "@/lib/universes";
import { InfoBox } from "@/components/ui/info-box";
import { credentialName, credentialNeedsValue, credentialUsers } from "@/lib/credential-value";
import {
  CredentialStatusBadge,
  NoValueChip,
  PasteCredentialDialog,
  ReplaceValueDialog,
  isReplaceable,
  valueActionLabel,
} from "@/components/credentials/credential-dialogs";
import { universeStore } from "@/lib/credential-store";
import { sharedVaultName, useUniverseVaults } from "@/lib/vaults";
import { useTemplateOwnership } from "@/lib/templates";
import type { TemplateOwnedResource } from "@lightspeed-ai/platform-shared";
import { TemplateOwnedNote, TemplateOwnerBadge } from "@/components/templates/template-owner";
import { SharedVaultNote } from "@/components/shared-vault-note";

export { isReplaceable };

/// Credential kinds listed as reusable credentials: pasted tokens and secrets,
/// GitHub App installations and custom OAuth.
const REUSABLE_CREDENTIAL_KINDS = new Set(["staticToken", "gitHubApp", "customOAuth"]);

/// A credential made for exactly one thing lives on that thing's page: model
/// keys on Models, and MCP server logins on MCP servers. Credential pickers
/// elsewhere still offer every credential.
export function isReusableCredential(credential: Pick<SecretCredential, "providerKind">): boolean {
  return REUSABLE_CREDENTIAL_KINDS.has(credential.providerKind);
}

export function CredentialsPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const permissions = useActionPermissions(universe?.id);

  if (isLoading) {
    return <LoadingNote />;
  }
  if (!universe || !permissions.can("configureResource")) {
    return <UniverseNotFound handle={handle} />;
  }

  return <CredentialList universeId={universe.id} handle={universe.handle} />;
}

function CredentialList({ universeId, handle }: { universeId: string; handle: string }) {
  const queryClient = useQueryClient();
  const [pasteOpen, setPasteOpen] = useState(false);
  const inventory = useQuery({
    queryKey: ["secrets", universeId],
    queryFn: () =>
      api<SecretsInventory>("GET", `/api/ui/universes/${universeId}/secrets`),
  });
  const github = useQuery({
    queryKey: ["integrations", "github", universeId],
    queryFn: () =>
      api<GitHubIntegration>("GET", `/api/ui/universes/${universeId}/integrations/github`),
  });
  const invalidate = () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: ["secrets", universeId] }),
      queryClient.invalidateQueries({ queryKey: ["credentials", universeId] }),
      queryClient.invalidateQueries({ queryKey: ["models", universeId] }),
      queryClient.invalidateQueries({ queryKey: ["integrations"] }),
    ]);

  const revokeCredential = useMutation({
    mutationFn: (credentialId: string) =>
      api<SecretCredential>(
        "DELETE",
        `/api/ui/universes/${universeId}/secrets/credentials/${encodeURIComponent(credentialId)}`,
      ),
    onSuccess: () => void invalidate(),
  });

  const store = universeStore(universeId);
  const ownership = useTemplateOwnership(universeId);
  const sharedCredentials = (inventory.data?.shared?.credentials ?? []).filter(
    (credential) => isReusableCredential(credential) && credential.status !== "revoked",
  );
  const vaults = useUniverseVaults(universeId, sharedCredentials.length > 0);
  const [replacing, setReplacing] = useState<SecretCredential | null>(null);
  // The open details: a credential of this universe by its id, or a shared
  // one by its vault and id.
  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const detailsTriggerRef = useRef<HTMLElement | null>(null);
  const [showRevoked, setShowRevoked] = useState(false);
  const allCredentials = inventory.data?.credentials ?? [];
  const reusable = allCredentials
    .filter(isReusableCredential)
    .sort((a, b) => b.createdAtMs - a.createdAtMs);
  const revokedCount = reusable.filter((credential) => credential.status === "revoked").length;
  const credentials = showRevoked ? reusable : reusable.filter((credential) => credential.status !== "revoked");
  const needingValue = reusable.filter(credentialNeedsValue);
  // Only to say where a credential is used; the page works without it.
  const mcpServers = useQuery({
    queryKey: ["mcp-servers", universeId],
    queryFn: () => api<McpServer[]>("GET", `/api/ui/universes/${universeId}/mcp-servers`),
    enabled: needingValue.length > 0 || selectedKey !== null,
  });
  const own = reusable.find((credential) => credential.credentialId === selectedKey);
  const sharedSelected = sharedCredentials.find((credential) => sharedKey(credential) === selectedKey);
  const selected = own
    ? { credential: own, vault: null }
    : sharedSelected
      ? { credential: sharedSelected, vault: sharedVaultName(vaults.data, sharedSelected.vault) ?? "a shared vault" }
      : null;
  const open = (key: string, trigger: HTMLElement | null) => {
    detailsTriggerRef.current = trigger;
    revokeCredential.reset();
    setSelectedKey(key);
  };

  return (
    <>
      <PageHeader
        title="Credentials"
        description="Tokens and secrets that agents in this universe use to connect to external services."
        actions={
          <Button onClick={() => setPasteOpen(true)}>
            <AddIcon data-icon="inline-start" />
            Add credential
          </Button>
        }
      />
      {needingValue.length > 0 && (
        <NeedsValueCallout
          credentials={needingValue}
          usedBy={(credential) => credentialUsers(credential.credentialId, mcpServers.data ?? [], inventory.data)}
          onSetValue={setReplacing}
        />
      )}
      <p className="mb-4 text-sm text-muted-foreground">
        Model keys are managed on{" "}
        <Link to={`/u/${handle}/models`} className="underline underline-offset-2">Models</Link>, MCP
        server logins on{" "}
        <Link to={`/u/${handle}/mcp-servers`} className="underline underline-offset-2">MCP servers</Link>.
      </p>
      {inventory.isLoading && <LoadingNote />}
      {inventory.error && (
        <ReadError error={inventory.error} loading={!inventory.data} />
      )}
      {inventory.data && reusable.length === 0 && sharedCredentials.length === 0 && (
        <EmptyState icon={CredentialIcon} title="No credentials yet">
          Tokens, environment secrets and GitHub App installations live here, for MCP servers,
          bot triggers and environments to reference. Values are never shown again; an
          environment's processes receive the ones assigned to it.
        </EmptyState>
      )}
      {(credentials.length > 0 || sharedCredentials.length > 0) && (
        <ResourceTable label="Credentials" columns={["Credential", "Type", "Exposure", "Last leased", "Status"]}>
          {credentials.map((credential) => (
            <ResourceRow key={credential.credentialId} name={credentialName(credential)} onOpen={(trigger) => open(credential.credentialId, trigger)}
              // The value is the one thing to change here, and only a
              // token's or secret's can be: its button marks the rows that can.
              action={isReplaceable(credential) ? (
                <Button variant="outline" size="sm" aria-label={`${valueActionLabel(credential)} of ${credentialName(credential)}`}
                  onClick={() => setReplacing(credential)}>
                  <RotateSecretIcon data-icon="inline-start" />
                  {valueActionLabel(credential)}
                </Button>
              ) : undefined}>
              <ResourceIdentityCell name={credentialName(credential)} subtitle={credential.credentialId} mono
                compactDescription={credentialTypeLabel(credential)}
                badge={<TemplateOwnerBadge owner={ownership.owner("credential", credential.credentialId)} className="mt-0.5" />} />
              <TableCell className="hidden whitespace-normal text-muted-foreground sm:table-cell">
                <CredentialType credential={credential} />
              </TableCell>
              <TableCell className="hidden sm:table-cell"><ExposureBadge credential={credential} /></TableCell>
              <TableCell className="hidden text-muted-foreground sm:table-cell"><LastLeased credential={credential} /></TableCell>
              <TableCell><CredentialStatus credential={credential} /></TableCell>
            </ResourceRow>
          ))}
          {/* Credentials from shared vaults: this universe uses them; a
              Platform Admin manages them, so their details offer no actions. */}
          {sharedCredentials.map((credential) => {
            const vault = sharedVaultName(vaults.data, credential.vault) ?? "a shared vault";
            return (
              <ResourceRow key={sharedKey(credential)} name={credentialName(credential)} onOpen={(trigger) => open(sharedKey(credential), trigger)}>
                <ResourceIdentityCell name={credentialName(credential)} subtitle={credential.credentialId} mono
                  compactDescription={credentialTypeLabel(credential)}
                  badge={<SharedVaultBadge credential={credential} vault={vault} />} />
                <TableCell className="hidden whitespace-normal text-muted-foreground sm:table-cell">
                  <CredentialType credential={credential} />
                </TableCell>
                <TableCell className="hidden sm:table-cell"><ExposureBadge credential={credential} /></TableCell>
                <TableCell className="hidden text-muted-foreground sm:table-cell"><LastLeased credential={credential} /></TableCell>
                <TableCell><CredentialStatus credential={credential} /></TableCell>
              </ResourceRow>
            );
          })}
        </ResourceTable>
      )}
      <ResourceDetailsDialog open={selected !== null}
        onOpenChange={(next) => { if (!next) setSelectedKey(null); }}
        title={selected ? credentialName(selected.credential) : "Credential"}
        description={selected?.vault
          ? `From the shared vault ${selected.vault}. A Platform Admin manages it; this universe uses it.`
          : "A token or secret that agents in this universe use. Its value is never shown again."}
        finalFocus={detailsTriggerRef}>
        {selected && (
          <CredentialDetails key={selectedKey} store={store} credential={selected.credential} vault={selected.vault}
            owner={selected.vault ? undefined : ownership.owner("credential", selected.credential.credentialId)}
            usedBy={credentialUsers(selected.credential.credentialId, mcpServers.data ?? [], inventory.data)}
            revoking={revokeCredential.isPending} revokeError={revokeCredential.error}
            onRevoke={() => revokeCredential.mutate(selected.credential.credentialId, { onSuccess: () => setSelectedKey(null) })}
            onChanged={() => void invalidate()} />
        )}
      </ResourceDetailsDialog>
      <ReplaceValueDialog
        key={replacing?.credentialId ?? "closed"}
        store={store}
        credential={replacing}
        onOpenChange={(open) => {
          if (!open) setReplacing(null);
        }}
        onReplaced={() => void invalidate()}
      />
      {inventory.data && reusable.length > 0 && credentials.length === 0 && sharedCredentials.length === 0 && (
        <p className="text-sm text-muted-foreground">Every credential here is revoked.</p>
      )}
      <div className="mt-3">
        <ShowHiddenToggle
          label="Show revoked credentials"
          count={revokedCount}
          checked={showRevoked}
          onCheckedChange={setShowRevoked}
        />
      </div>

      {github.error && (
        <ReadError error={github.error} loading={!github.data} prefix="GitHub Apps unavailable" className="mt-8" />
      )}
      <GitHubAppList integration={github.data} className="mt-8" />

      <PasteCredentialDialog
        store={store}
        open={pasteOpen}
        onOpenChange={setPasteOpen}
        onCreated={invalidate}
        existingCredentials={allCredentials}
      />
    </>
  );
}

/// A shared credential's key in the list: its vault and its id.
function sharedKey(credential: SecretCredential): string {
  return `${credential.vault}/${credential.credentialId}`;
}

/// What kind of credential it is, with what created it.
function CredentialType({ credential }: { credential: SecretCredential }) {
  return (
    // The chip goes to the next line when the column is narrow.
    <span className="inline-flex flex-wrap items-center gap-x-2 gap-y-1">
      {credentialTypeLabel(credential)}
      {managedBy(credential) && <Badge variant="outline" className="font-normal">{managedBy(credential)}</Badge>}
    </span>
  );
}

/// Who manages a shared credential, under its name, where a template's
/// credential says which template manages it.
function SharedVaultBadge({ credential, vault }: { credential: SecretCredential; vault: string }) {
  return (
    <Badge variant="outline" className="mt-0.5 max-w-full font-normal text-muted-foreground"
      title={`From the shared vault ${vault}, managed by a Platform Admin${credential.audience ? `; only for ${credential.audience}` : ""}.`}>
      <span className="min-w-0 truncate">Shared from vault {vault}</span>
    </Badge>
  );
}

function ExposureBadge({ credential }: { credential: SecretCredential }) {
  return <Badge variant={credential.exposure === "retrievable" ? "secondary" : "outline"}>{credential.exposure}</Badge>;
}

function LastLeased({ credential }: { credential: SecretCredential }) {
  return (
    <>
      {credential.lastLeasedAtMs ? formatTimestamp(credential.lastLeasedAtMs) : "Never"}
      {credential.leaseCount > 0 && <span className="ml-1 text-xs">({credential.leaseCount})</span>}
    </>
  );
}

function CredentialStatus({ credential }: { credential: SecretCredential }) {
  return (
    <span className="inline-flex flex-wrap items-center gap-1.5">
      <CredentialStatusBadge status={credential.status} />
      {credentialNeedsValue(credential) && <NoValueChip />}
    </span>
  );
}

/// One credential: what it is, where it is used, and, for one of this
/// universe's own, its actions. Its value is set or replaced in a dialog
/// over this one. A credential a template manages is revoked by
/// uninstalling the template; its value is still set and replaced here. A
/// shared vault's credential is the Platform Admin's to change.
function CredentialDetails({ store, credential, vault, owner, usedBy, revoking, revokeError, onRevoke, onChanged }: {
  store: ReturnType<typeof universeStore>;
  credential: SecretCredential;
  vault: string | null;
  owner: TemplateOwnedResource | undefined;
  usedBy: string[];
  revoking: boolean;
  revokeError: Error | null;
  onRevoke: () => void;
  onChanged: () => void;
}) {
  const [settingValue, setSettingValue] = useState(false);
  const replaceable = !vault && isReplaceable(credential);
  const revocable = !vault && credential.status !== "revoked" && !owner;
  return (
    <>
      {/* Who manages it comes first: what follows is read with it in mind. */}
      {vault && <SharedVaultNote vault={vault} />}
      <TemplateOwnedNote owner={owner} value />
      {credentialNeedsValue(credential) && !vault && (
        <InfoBox tone="warning" title="No value yet">Anything that uses it fails until its value is set.</InfoBox>
      )}
      <ResourceDetailsGrid>
        <ResourceDetail label="Credential ID" mono>{credential.credentialId}</ResourceDetail>
        <ResourceDetail label="Status"><CredentialStatus credential={credential} /></ResourceDetail>
        <ResourceDetail label="Type"><CredentialType credential={credential} /></ResourceDetail>
        <ResourceDetail label="Provider" mono>{credential.providerId}</ResourceDetail>
        <ResourceDetail label="Exposure"><ExposureBadge credential={credential} /></ResourceDetail>
        {credential.audience && <ResourceDetail label="Audience" mono>{credential.audience}</ResourceDetail>}
        {credential.scopes && credential.scopes.length > 0 && <ResourceDetail label="Scopes" mono>{credential.scopes.join(" ")}</ResourceDetail>}
        {credential.expiresAtMs ? <ResourceDetail label="Expires">{formatTimestamp(credential.expiresAtMs)}</ResourceDetail> : null}
        <ResourceDetail label="Last leased"><LastLeased credential={credential} /></ResourceDetail>
        <ResourceDetail label="Created">{formatTimestamp(credential.createdAtMs)}</ResourceDetail>
        <ResourceDetail label="Updated">{formatTimestamp(credential.updatedAtMs)}</ResourceDetail>
        {usedBy.length > 0 && <ResourceDetail label="Used by">{usedBy.join(", ")}</ResourceDetail>}
      </ResourceDetailsGrid>
      {(replaceable || revocable || revokeError) && (
        <ResourceActions>
          {revokeError && <p role="alert" className="basis-full text-sm text-destructive">{revokeError.message}</p>}
          {revocable && (
            <ConfirmDangerButton label="Revoke credential" title="Revoke this credential?" pending={revoking}
              description={<>Anything referencing <span className="font-mono text-xs">{credential.credentialId}</span> will stop receiving its token. This cannot be undone.</>}
              onConfirm={onRevoke} />
          )}
          {replaceable && (
            <Button size="sm" className="ml-auto" onClick={() => setSettingValue(true)}>
              <RotateSecretIcon data-icon="inline-start" />
              {valueActionLabel(credential)}
            </Button>
          )}
        </ResourceActions>
      )}
      <ReplaceValueDialog
        key={settingValue ? "open" : "closed"}
        store={store}
        credential={settingValue ? credential : null}
        onOpenChange={(next) => { if (!next) setSettingValue(false); }}
        onReplaced={onChanged}
      />
    </>
  );
}

/// The credentials that were declared without a value, each with where it is
/// used and a way to set it, above the list so nobody has to look for them.
function NeedsValueCallout({
  credentials,
  usedBy,
  onSetValue,
}: {
  credentials: SecretCredential[];
  usedBy: (credential: SecretCredential) => string[];
  onSetValue: (credential: SecretCredential) => void;
}) {
  const title = credentials.length === 1 ? "1 credential needs a value" : `${credentials.length} credentials need a value`;
  return (
    <InfoBox tone="warning" title={title} className="mb-4">
      <p>Anything that uses one fails until its value is set.</p>
      <ul className="mt-2 grid gap-2">
        {credentials.map((credential) => {
          const users = usedBy(credential);
          return (
            <li key={credential.credentialId} className="flex flex-wrap items-center gap-x-3 gap-y-1">
              <div className="grid min-w-0 flex-1 gap-0.5">
                <span className="font-medium text-foreground">
                  {credentialName(credential)}
                  {credential.displayName && (
                    <span className="ml-1.5 font-mono font-normal text-muted-foreground">{credential.credentialId}</span>
                  )}
                </span>
                {users.length > 0 && <span className="text-muted-foreground">Used by: {users.join(", ")}</span>}
              </div>
              <Button size="xs" aria-label={`Set value of ${credentialName(credential)}`} onClick={() => onSetValue(credential)}>
                Set value
              </Button>
            </li>
          );
        })}
      </ul>
    </InfoBox>
  );
}

/// What created a credential, for the list tag; null for plain tokens and secrets.
function managedBy(credential: SecretCredential): string | null {
  return credential.providerKind === "gitHubApp" ? "GitHub App" : null;
}

function credentialTypeLabel(credential: SecretCredential): string {
  if (credential.providerId === "environment-secret") return "Environment secret";
  if (credential.providerKind === "staticToken") return "Token";
  if (credential.hasRefreshToken) return "OAuth (refreshable)";
  return credential.providerKind;
}

function formatTimestamp(timestampMs: number): string {
  if (!timestampMs) return "—";
  return new Intl.DateTimeFormat(undefined, {
    dateStyle: "medium",
    timeStyle: "short",
  }).format(new Date(timestampMs));
}
