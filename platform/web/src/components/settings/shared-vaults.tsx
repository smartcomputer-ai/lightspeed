import type { ReactNode } from "react";
import { Link } from "react-router-dom";
import { MAX_SHARED_UNIVERSE_VAULTS, type UniverseVaultEntry, type VaultRuleScope } from "@lightspeed-ai/platform-shared";
import type { Universe } from "@/api";
import { AddIcon, LockedIcon, MoveDownIcon, MoveUpIcon, RemoveIcon } from "@/icons";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Table, TableActionsCell, TableBody, TableCard, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { UniverseIcon } from "@/components/universe-icon";
import { adminVaultPath } from "@/lib/admin-vaults";
import { useDeploymentPermissions } from "@/lib/permissions";
import { templateName } from "@/lib/templates";
import { usePutUniverseVaultChoices, useUniverseVaultChoices, vaultName } from "@/lib/vaults";

const REQUIRED_FOR: Record<VaultRuleScope, string> = {
  deployment: "Required for all universes",
  organization: "Required for this organization",
  personalOrganizations: "Required for personal organizations",
};

/// A shared vault's picture: the safe of the universe illustrations, in gold.
function VaultIllustration({ className }: { className?: string }) {
  return <UniverseIcon icon="safe" iconColor="amber" className={className} />;
}

/// The shared vaults a universe uses, in the order they are looked through,
/// then the offered ones it can add. Platform Admins require vaults, which
/// stay locked on this page, and offer others, which the universe's admins choose
/// and order. An installed template attaches the vaults it lists, between
/// the chosen and the required ones; those are locked too, and go when the
/// template is uninstalled. Each change is saved at once.
export function SharedVaults({ universe }: { universe: Universe }) {
  const entries = useUniverseVaultChoices(universe.id);
  const save = usePutUniverseVaultChoices(universe.id);
  const managesVaults = useDeploymentPermissions().can("manageVaults");
  const all = entries.data ?? [];
  // Everything but the offered vaults nobody chose, in lookup order; a vault
  // not attached yet goes last.
  const used = all
    .filter((entry) => entry.attached || entry.chosen || entry.mode === "required")
    .sort((left, right) => (left.position ?? Infinity) - (right.position ?? Infinity));
  const chosen = used.filter((entry) => entry.chosen && entry.mode === "offered").map((entry) => entry.vaultId);
  // An offered vault a template attached is in use already.
  const available = all
    .filter((entry) => entry.mode === "offered" && !entry.chosen && !entry.attached)
    .sort((left, right) => vaultName(left).localeCompare(vaultName(right)));
  const choose = (vaults: string[]) => save.mutate(vaults);
  const move = (vaultId: string, by: -1 | 1) => {
    const next = chosen.slice();
    const index = next.indexOf(vaultId);
    [next[index], next[index + by]] = [next[index + by]!, next[index]!];
    choose(next);
  };
  // Template vaults never block a choice: past the limit, they give way.
  const full = used.filter((entry) => entry.chosen || entry.mode === "required").length >= MAX_SHARED_UNIVERSE_VAULTS;
  const href = (entry: UniverseVaultEntry) => managesVaults ? adminVaultPath(entry.handle) : undefined;
  return (
    <section id="shared-vaults" aria-labelledby="shared-vaults-heading" className="scroll-mt-6">
      <h2 id="shared-vaults-heading" className="mb-3 text-base font-semibold">Shared vaults</h2>
      {entries.isLoading && <p className="text-sm text-muted-foreground">Loading…</p>}
      {entries.error && <p role="alert" className="text-sm text-destructive">{entries.error.message}</p>}
      {entries.data && used.length === 0 && (
        <p className="text-sm text-muted-foreground">This universe uses no shared vault.</p>
      )}
      {used.length > 0 && (
        <TableCard>
          <Table aria-label="Shared vaults in lookup order" className="[&_td]:px-3 [&_td]:py-3 [&_th]:px-3">
            <TableHeader>
              <TableRow>
                <TableHead scope="col" className="w-0">Order</TableHead>
                <TableHead scope="col">Vault</TableHead>
                <TableHead scope="col" className="hidden sm:table-cell">Source</TableHead>
                <TableHead scope="col" className="w-0"><span className="sr-only">Actions</span></TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {used.map((entry) => {
                const movable = entry.chosen && entry.mode === "offered";
                return (
                  <TableRow key={entry.vaultId} className="hover:bg-transparent">
                    <TableCell className="text-center tabular-nums text-muted-foreground">{entry.position ?? "–"}</TableCell>
                    <TableCell className="max-w-40 sm:max-w-72"><VaultName entry={entry} href={href(entry)} /></TableCell>
                    <TableCell className="hidden text-muted-foreground sm:table-cell">
                      {entry.mode === "required" ? (
                        <Locked>{REQUIRED_FOR[entry.scope]}</Locked>
                      ) : !entry.chosen && entry.templates.length > 0 ? (
                        <Locked>From template {entry.templates.map((template) => templateName(template)).join(", ")}</Locked>
                      ) : "Chosen by an admin"}
                    </TableCell>
                    <TableActionsCell>
                      {movable && (
                        <span className="inline-flex items-center gap-0.5">
                          <Button variant="ghost" size="icon-sm" aria-label={`Move ${vaultName(entry)} up`}
                            disabled={save.isPending || chosen.indexOf(entry.vaultId) <= 0} onClick={() => move(entry.vaultId, -1)}>
                            <MoveUpIcon />
                          </Button>
                          <Button variant="ghost" size="icon-sm" aria-label={`Move ${vaultName(entry)} down`}
                            disabled={save.isPending || chosen.indexOf(entry.vaultId) === chosen.length - 1}
                            onClick={() => move(entry.vaultId, 1)}>
                            <MoveDownIcon />
                          </Button>
                          <Button variant="ghost" size="icon-sm" className="text-destructive" aria-label={`Remove ${vaultName(entry)}`}
                            disabled={save.isPending} onClick={() => choose(chosen.filter((id) => id !== entry.vaultId))}>
                            <RemoveIcon />
                          </Button>
                        </span>
                      )}
                    </TableActionsCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        </TableCard>
      )}
      {used.length > 0 && (
        <p className="mt-3 text-sm text-muted-foreground">
          This universe's own vault comes first, then these, from the top. When two vaults have a model provider with the same ID, the higher one is used.
        </p>
      )}
      {save.error && <p role="alert" className="mt-2 text-sm text-destructive">{save.error.message}</p>}
      {entries.data && (
        <div className="mt-6">
          <h3 className="mb-3 text-sm font-medium">Offered vaults</h3>
          {full ? (
            <p className="text-sm text-muted-foreground">A universe uses at most {MAX_SHARED_UNIVERSE_VAULTS} shared vaults.</p>
          ) : available.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              {all.some((entry) => entry.mode === "offered")
                ? "Every vault offered to this universe is already in use."
                : "No other shared vault is offered to this universe."}
            </p>
          ) : (
            <ul aria-label="Offered vaults" className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
              {available.map((entry) => (
                <li key={entry.vaultId} className="grid">
                  <Card size="sm" className="flex-row items-center gap-3 px-4">
                    <VaultName entry={entry} href={href(entry)} />
                    <Button variant="outline" size="sm" aria-label={`Use ${vaultName(entry)}`} disabled={save.isPending}
                      onClick={() => choose([...chosen, entry.vaultId])}>
                      <AddIcon data-icon="inline-start" />
                      Use
                    </Button>
                  </Card>
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
    </section>
  );
}

function Locked({ children }: { children: ReactNode }) {
  return (
    <span className="inline-flex items-center gap-1.5">
      <LockedIcon aria-hidden="true" className="size-3.5 shrink-0" />
      {children}
    </span>
  );
}

function VaultName({ entry, href }: { entry: UniverseVaultEntry; href: string | undefined }) {
  return (
    <span className="flex min-w-0 flex-1 items-center gap-3">
      <VaultIllustration className="size-8" />
      <span className="grid min-w-0 gap-0.5">
        {href
          ? <Link to={href} data-vault-name className="truncate font-medium hover:underline">{vaultName(entry)}</Link>
          : <span data-vault-name className="truncate font-medium">{vaultName(entry)}</span>}
        <span className="truncate font-mono text-xs text-muted-foreground">
          {entry.handle}
          {!entry.attached && (entry.chosen || entry.mode === "required") && <span className="font-sans"> · not in use yet</span>}
        </span>
      </span>
    </span>
  );
}
