import { useState, type FormEvent } from "react";
import { useNavigate } from "react-router-dom";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import type { VaultRuleView } from "@lightspeed-ai/platform-shared";
import { api, type Vault } from "@/api";
import { AddIcon, VaultIcon } from "@/icons";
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
import { TableCell } from "@/components/ui/table";
import { EmptyState, LoadingNote, PageHeader } from "@/components/page";
import { ReadError } from "@/components/read-error";
import { ResourceIdentityCell, ResourceLinkRow, ResourceTable } from "@/components/resource-table";
import {
  adminVaultPath,
  sortVaultRules,
  useAdminVaults,
  useAllVaultRules,
  vaultHandleSchema,
  VAULT_HANDLE_MAX_LENGTH,
} from "@/lib/admin-vaults";
import { vaultName } from "@/lib/vaults";

/// Every shared vault on the deployment, for Platform Admins, with where it
/// applies. A row opens the vault's own page, where its contents and rules
/// are managed.
export function AdminVaultsPage() {
  const client = useQueryClient();
  const navigate = useNavigate();
  const vaults = useAdminVaults();
  const rules = useAllVaultRules();
  const [createOpen, setCreateOpen] = useState(false);
  const rows = (vaults.data ?? []).slice().sort((left, right) => vaultName(left).localeCompare(vaultName(right)));
  return (
    <>
      <PageHeader
        title="Vaults"
        description="Model providers and credentials set once and shared with universes. A vault's rules say where it applies: required in the universes they reach, or offered there for each universe's admins to choose."
        actions={
          <Button onClick={() => setCreateOpen(true)}>
            <AddIcon data-icon="inline-start" />
            New vault
          </Button>
        }
      />
      {vaults.isLoading && <LoadingNote />}
      {vaults.error && <ReadError error={vaults.error} loading={!vaults.data} prefix="Vaults unavailable" />}
      {rules.error && <ReadError error={rules.error} loading={!rules.data} prefix="Rules unavailable" />}
      {vaults.data && rows.length === 0 && (
        <EmptyState icon={VaultIcon} title="No shared vaults yet">
          A vault holds model providers and credentials that several universes use without each setting them again.
        </EmptyState>
      )}
      {rows.length > 0 && (
        <ResourceTable label="Vaults" columns={["Vault", "Applies to", "Universes"]}>
          {rows.map((vault) => (
            <ResourceLinkRow key={vault.vaultId} name={vaultName(vault)} to={adminVaultPath(vault.handle)}>
              <ResourceIdentityCell name={vaultName(vault)} subtitle={vault.handle} mono />
              <TableCell className="hidden text-muted-foreground sm:table-cell">
                {rules.data && appliesTo(rules.data.filter((rule) => rule.vaultId === vault.vaultId))}
              </TableCell>
              <TableCell className="tabular-nums text-muted-foreground">{vault.universes}</TableCell>
            </ResourceLinkRow>
          ))}
        </ResourceTable>
      )}
      {createOpen && (
        <NewVaultDialog
          close={() => setCreateOpen(false)}
          created={async (vault) => {
            await client.invalidateQueries({ queryKey: ["admin-vaults"] });
            navigate(adminVaultPath(vault.handle));
          }}
        />
      )}
    </>
  );
}

const SCOPE_LABELS = { deployment: "All universes", personalOrganizations: "Personal" } as const;

/// A vault's rules in a few words, such as "All universes · required, research · offered".
function appliesTo(rules: readonly VaultRuleView[]): string {
  if (rules.length === 0) return "Not attached";
  return sortVaultRules(rules).map((rule) => {
    const target = rule.scope === "organization" ? rule.organizationHandle ?? rule.organizationId ?? "organization" : SCOPE_LABELS[rule.scope];
    return `${target} · ${rule.mode}`;
  }).join(", ");
}

function NewVaultDialog({ close, created }: { close: () => void; created: (vault: Vault) => Promise<void> }) {
  const [handle, setHandle] = useState("");
  const [displayName, setDisplayName] = useState("");
  const valid = vaultHandleSchema.safeParse(handle.trim()).success;
  const create = useMutation({
    mutationFn: () => api<Vault>("POST", "/api/ui/admin/vaults", {
      handle: handle.trim(),
      ...(displayName.trim() ? { displayName: displayName.trim() } : {}),
    }),
    onSuccess: created,
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (valid) create.mutate();
  };
  return (
    <Dialog open onOpenChange={(open) => { if (!open) close(); }}>
      <DialogContent className="max-h-[min(92dvh,800px)] overflow-y-auto sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>New vault</DialogTitle>
          <DialogDescription>
            An empty vault. Add model providers and credentials next, then set where it applies.
          </DialogDescription>
        </DialogHeader>
        <form onSubmit={submit} className="grid gap-4">
          <Field>
            <FieldLabel htmlFor="vault-handle">Handle</FieldLabel>
            <Input id="vault-handle" value={handle} onChange={(event) => setHandle(event.target.value)}
              placeholder="team-keys" maxLength={VAULT_HANDLE_MAX_LENGTH} className="font-mono" required autoFocus />
            <FieldDescription>
              The vault's unique name on this deployment. Lowercase letters, digits and hyphens.
            </FieldDescription>
          </Field>
          <Field>
            <FieldLabel htmlFor="vault-display-name">Display name (optional)</FieldLabel>
            <Input id="vault-display-name" value={displayName} onChange={(event) => setDisplayName(event.target.value)}
              placeholder="Team keys" maxLength={200} />
          </Field>
          {create.error && <p role="alert" className="text-sm text-destructive">{create.error.message}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={close} disabled={create.isPending}>Cancel</Button>
            <Button type="submit" disabled={create.isPending || !valid}>
              {create.isPending ? "Creating…" : "Create vault"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
