import { useActionPermissions } from "@/lib/permissions";
import { ReadError } from "@/components/read-error";
import { useState, type FormEvent } from "react";
import { Link } from "react-router-dom";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { AddIcon, CredentialIcon, GitHubLogo, RevokeIcon, RotateSecretIcon, RowLinkIcon, SecretIcon } from "@/icons";
import {
  api,
  type GitHubApp,
  type GitHubIntegration,
  type McpServer,
  type SecretGrant,
  type SecretsInventory,
} from "@/api";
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
import { Checkbox } from "@/components/ui/checkbox";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { SettingsDisclosure } from "@/components/ui/settings-disclosure";
import { Textarea } from "@/components/ui/textarea";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  IdText,
  Table,
  TableActionsCell,
  TableBody,
  TableCard,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
  TableTitleCell,
} from "@/components/ui/table";
import { EmptyState, LoadingNote, PageHeader, SectionHeader, ShowHiddenToggle, UniverseNotFound } from "@/components/page";
import {
  GitHubAppDetails,
  GitHubAppForm,
  GitHubAppStatusBadge,
} from "@/components/credentials/github-app";
import { useActiveUniverse } from "@/lib/universes";
import { InfoBox } from "@/components/ui/info-box";
import { credentialName, credentialNeedsValue, credentialUsers } from "@/lib/credential-value";

type SecretKind = "token" | "environment";

/// Grant kinds listed as reusable credentials: pasted tokens and secrets,
/// GitHub App installations and custom OAuth.
const REUSABLE_CREDENTIAL_KINDS = new Set(["staticToken", "gitHubApp", "customOAuth"]);

/// A credential made for exactly one thing lives on that thing's page: model
/// keys on Models, and MCP server logins on MCP servers. Credential pickers
/// elsewhere still offer every grant.
export function isReusableCredential(grant: Pick<SecretGrant, "providerKind">): boolean {
  return REUSABLE_CREDENTIAL_KINDS.has(grant.providerKind);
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
  const [gitHubOpen, setGitHubOpen] = useState(false);
  const [selectedApp, setSelectedApp] = useState<string | null>(null);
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
      queryClient.invalidateQueries({ queryKey: ["credential-grants", universeId] }),
      queryClient.invalidateQueries({ queryKey: ["models", universeId] }),
      queryClient.invalidateQueries({ queryKey: ["integrations"] }),
    ]);

  const revokeGrant = useMutation({
    mutationFn: (grantId: string) =>
      api<SecretGrant>(
        "DELETE",
        `/api/ui/universes/${universeId}/secrets/grants/${encodeURIComponent(grantId)}`,
      ),
    onSuccess: () => void invalidate(),
  });

  const [replacing, setReplacing] = useState<SecretGrant | null>(null);
  const [showRevoked, setShowRevoked] = useState(false);
  const allGrants = inventory.data?.grants ?? [];
  const reusable = allGrants
    .filter(isReusableCredential)
    .sort((a, b) => b.createdAtMs - a.createdAtMs);
  const revokedCount = reusable.filter((grant) => grant.status === "revoked").length;
  const grants = showRevoked ? reusable : reusable.filter((grant) => grant.status !== "revoked");
  const needingValue = reusable.filter(credentialNeedsValue);
  // Only to say where a credential without a value is used; the page works
  // without it.
  const mcpServers = useQuery({
    queryKey: ["mcp-servers", universeId],
    queryFn: () => api<McpServer[]>("GET", `/api/ui/universes/${universeId}/mcp-servers`),
    enabled: needingValue.length > 0,
  });
  const apps = github.data?.apps ?? [];
  const appGrants = (app: GitHubApp) =>
    (github.data?.grants ?? []).filter((grant) => grant.providerId === app.providerId);
  const openApp = apps.find((app) => app.providerId === selectedApp) ?? null;

  return (
    <>
      <PageHeader
        title="Credentials"
        description="Tokens and secrets that agents in this universe use to connect to external services. Manage keys for accessing Lightspeed under Settings → API keys, or Admin → organization → API keys. A brokered credential stays in Lightspeed; a retrievable credential can also be assigned to an environment or leased by trusted services."
        actions={
          <DropdownMenu>
            <DropdownMenuTrigger render={<Button />}>
              <AddIcon data-icon="inline-start" />
              Add credential
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end">
              <DropdownMenuItem onClick={() => setPasteOpen(true)}>
                <SecretIcon />
                Paste a token or secret
              </DropdownMenuItem>
              <DropdownMenuItem onClick={() => setGitHubOpen(true)}>
                <GitHubLogo />
                Connect a GitHub App
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        }
      />
      {needingValue.length > 0 && (
        <NeedsValueCallout
          grants={needingValue}
          usedBy={(grant) => credentialUsers(grant.grantId, mcpServers.data ?? [], inventory.data)}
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
      {revokeGrant.error && (
        <p className="mb-4 text-sm text-destructive">{revokeGrant.error.message}</p>
      )}
      {inventory.data && reusable.length === 0 && (
        <EmptyState icon={CredentialIcon} title="No credentials yet">
          Tokens, environment secrets and GitHub App installations live here, for MCP servers,
          bot triggers and environments to reference. Values are never shown again; an
          environment's processes receive the ones assigned to it.
        </EmptyState>
      )}
      {grants.length > 0 && (
        <TableCard>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Credential</TableHead>
                <TableHead>Provider</TableHead>
                <TableHead>Type</TableHead>
                <TableHead>Exposure</TableHead>
                <TableHead>Last leased</TableHead>
                <TableHead>Status</TableHead>
                <TableHead className="w-0" />
              </TableRow>
            </TableHeader>
            <TableBody>
              {grants.map((grant) => (
                <TableRow key={grant.grantId}>
                  <TableTitleCell
                    title={grant.displayName ?? grant.subjectHint ?? "Unnamed credential"}
                    subtitle={grant.grantId}
                  />
                  <TableCell className="max-w-48 text-muted-foreground">
                    <IdText>{grant.providerId}</IdText>
                  </TableCell>
                  <TableCell className="text-muted-foreground">
                    {grantTypeLabel(grant)}
                    {managedBy(grant) && (
                      <Badge variant="outline" className="ml-2 font-normal">
                        {managedBy(grant)}
                      </Badge>
                    )}
                  </TableCell>
                  <TableCell>
                    <Badge variant={grant.exposure === "retrievable" ? "secondary" : "outline"}>
                      {grant.exposure}
                    </Badge>
                  </TableCell>
                  <TableCell className="text-muted-foreground">
                    {grant.lastLeasedAtMs ? formatTimestamp(grant.lastLeasedAtMs) : "Never"}
                    {grant.leaseCount > 0 && (
                      <span className="ml-1 text-xs">({grant.leaseCount})</span>
                    )}
                  </TableCell>
                  <TableCell>
                    <span className="inline-flex flex-wrap items-center gap-1.5">
                      <GrantStatusBadge status={grant.status} />
                      {credentialNeedsValue(grant) && <NoValueChip />}
                    </span>
                  </TableCell>
                  <TableActionsCell>
                    {isReplaceable(grant) && (
                      <Button
                        variant="ghost"
                        size="icon-sm"
                        aria-label={`${valueActionLabel(grant)} of ${grant.displayName ?? grant.grantId}`}
                        title={valueActionLabel(grant)}
                        onClick={() => setReplacing(grant)}
                      >
                        <RotateSecretIcon />
                      </Button>
                    )}
                    {grant.status !== "revoked" && (
                      <AlertDialog>
                        <AlertDialogTrigger
                          render={
                            <Button
                              variant="ghost"
                              size="icon-sm"
                              className="text-destructive"
                              aria-label={`Revoke ${grant.displayName ?? grant.grantId}`}
                            />
                          }
                        >
                          <RevokeIcon />
                        </AlertDialogTrigger>
                        <AlertDialogContent>
                          <AlertDialogHeader>
                            <AlertDialogTitle>Revoke this credential?</AlertDialogTitle>
                            <AlertDialogDescription>
                              Anything referencing{" "}
                              <span className="font-mono text-xs">{grant.grantId}</span>{" "}
                              will stop receiving its token. This cannot be undone.
                            </AlertDialogDescription>
                          </AlertDialogHeader>
                          <AlertDialogFooter>
                            <AlertDialogCancel>Cancel</AlertDialogCancel>
                            <AlertDialogAction
                              className="bg-destructive text-white hover:bg-destructive/90"
                              onClick={() => revokeGrant.mutate(grant.grantId)}
                            >
                              Revoke credential
                            </AlertDialogAction>
                          </AlertDialogFooter>
                        </AlertDialogContent>
                      </AlertDialog>
                    )}
                  </TableActionsCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </TableCard>
      )}
      <ReplaceValueDialog
        key={replacing?.grantId ?? "closed"}
        universeId={universeId}
        grant={replacing}
        onOpenChange={(open) => {
          if (!open) setReplacing(null);
        }}
        onReplaced={() => void invalidate()}
      />
      {inventory.data && reusable.length > 0 && grants.length === 0 && (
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
      {apps.length > 0 && (
        <section className="mt-8">
          <SectionHeader
            title="GitHub Apps"
            description="Open an App to grant its installations; each granted installation is listed above as a credential."
          />
          <TableCard>
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>App</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead className="w-0" />
                </TableRow>
              </TableHeader>
              <TableBody>
                {apps.map((app) => {
                  const granted = appGrants(app).filter((grant) => grant.status === "active").length;
                  return (
                    <TableRow
                      key={app.providerId}
                      className="cursor-action"
                      onClick={() => setSelectedApp(app.providerId)}
                    >
                      <TableCell>
                        <div className="flex items-center gap-3">
                          <GitHubLogo className="shrink-0" />
                          <div className="grid gap-0.5">
                            <span className="font-medium">
                              {app.displayName ?? `GitHub App ${app.config.appId}`}
                            </span>
                            <span className="text-xs text-muted-foreground">
                              App ID {app.config.appId} · {granted} installation{granted === 1 ? "" : "s"} granted
                            </span>
                          </div>
                        </div>
                      </TableCell>
                      <TableCell>
                        <GitHubAppStatusBadge app={app} />
                      </TableCell>
                      <TableCell className="text-muted-foreground">
                        <RowLinkIcon className="size-4" />
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          </TableCard>
        </section>
      )}

      <p className="mt-6 text-sm text-muted-foreground">
        GitHub App installations and OAuth connections appear here automatically; revoking one
        here disconnects it there.
      </p>
      <PasteCredentialDialog
        universeId={universeId}
        open={pasteOpen}
        onOpenChange={setPasteOpen}
        onCreated={invalidate}
        existingGrants={allGrants}
      />
      <AddGitHubAppDialog
        universeId={universeId}
        open={gitHubOpen}
        onOpenChange={setGitHubOpen}
        onCreated={invalidate}
      />
      <Dialog
        open={openApp !== null}
        onOpenChange={(open) => {
          if (!open) setSelectedApp(null);
        }}
      >
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-2xl">
          {openApp && (
            <>
              <DialogHeader>
                <DialogTitle className="flex items-center gap-2">
                  <GitHubLogo size={18} />
                  {openApp.displayName ?? `GitHub App ${openApp.config.appId}`}
                </DialogTitle>
              </DialogHeader>
              <GitHubAppDetails
                universeId={universeId}
                app={openApp}
                grants={appGrants(openApp)}
                onChanged={() => void invalidate()}
                onRemoved={() => {
                  void invalidate();
                  setSelectedApp(null);
                }}
              />
            </>
          )}
        </DialogContent>
      </Dialog>
    </>
  );
}

/// Register a GitHub App; its installations are granted from its details.
function AddGitHubAppDialog({
  universeId,
  open,
  onOpenChange,
  onCreated,
}: {
  universeId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onCreated: () => void;
}) {
  const [done, setDone] = useState(false);
  const close = () => {
    onOpenChange(false);
    setDone(false);
  };
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) close();
        else onOpenChange(true);
      }}
    >
      <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-lg">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <GitHubLogo size={18} /> GitHub App
          </DialogTitle>
        </DialogHeader>
        {done ? (
          <div className="grid gap-3 text-sm">
            <p>
              GitHub App added. Open it under GitHub Apps to grant installations once the App is
              installed on your GitHub accounts.
            </p>
            <DialogFooter>
              <Button onClick={close}>Done</Button>
            </DialogFooter>
          </div>
        ) : (
          <GitHubAppForm
            universeId={universeId}
            onCreated={() => {
              onCreated();
              setDone(true);
            }}
            onCancel={close}
          />
        )}
      </DialogContent>
    </Dialog>
  );
}

function PasteCredentialDialog({
  universeId,
  open,
  onOpenChange,
  onCreated,
  existingGrants,
}: {
  universeId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onCreated: () => void;
  existingGrants: SecretGrant[];
}) {
  const [kind, setKind] = useState<SecretKind>("environment");
  const [displayName, setDisplayName] = useState("");
  const [grantId, setGrantId] = useState("");
  const [secret, setSecret] = useState("");
  const [retrievable, setRetrievable] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const reset = () => {
    setKind("environment");
    setDisplayName("");
    setGrantId("");
    setSecret("");
    setRetrievable(false);
    setError(null);
    create.reset();
  };

  const create = useMutation<SecretGrant, Error, void>({
    mutationFn: () => {
      if (kind === "environment") {
        return api<SecretGrant>(
          "POST",
          `/api/ui/universes/${universeId}/secrets/environment`,
          {
            value: secret,
            ...(grantId.trim() ? { grantId: grantId.trim() } : {}),
            ...(displayName.trim() ? { displayName: displayName.trim() } : {}),
          },
        );
      }
      return api<SecretGrant>(
        "POST",
        `/api/ui/universes/${universeId}/secrets/grants`,
        {
          token: secret,
          exposure: retrievable ? "retrievable" : "brokered",
          ...(grantId.trim() ? { grantId: grantId.trim() } : {}),
          ...(displayName.trim() ? { displayName: displayName.trim() } : {}),
        },
      );
    },
    onSuccess: () => {
      onCreated();
      onOpenChange(false);
      reset();
    },
    onError: (reason) => setError(reason.message),
  });

  const idConflict = existingGrants.find(
    (candidate) => candidate.grantId === grantId.trim(),
  );

  const changeKind = (nextKind: SecretKind) => {
    setKind(nextKind);
    setGrantId("");
    setSecret("");
    setRetrievable(false);
    setError(null);
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!secret) {
      setError("a secret value is required");
      return;
    }
    if (idConflict) {
      setError(credentialIdConflictMessage(idConflict));
      return;
    }
    create.mutate();
  };

  return (
    <Dialog
      open={open}
      onOpenChange={(nextOpen) => {
        onOpenChange(nextOpen);
        if (!nextOpen) {
          reset();
        }
      }}
    >
      <DialogContent className="max-h-[90vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>Paste a token or secret</DialogTitle>
          <DialogDescription>
            The value is sent once to Lightspeed, encrypted, and never returned to this browser.
          </DialogDescription>
        </DialogHeader>
        <form onSubmit={submit} className="grid gap-4">
          <Field>
            <FieldLabel>Secret type</FieldLabel>
            <Select value={kind} onValueChange={(value) => changeKind(value as SecretKind)}>
              <SelectTrigger className="w-full" aria-label="Secret type">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="environment">Environment secret</SelectItem>
                <SelectItem value="token">Token</SelectItem>
              </SelectContent>
            </Select>
            <FieldDescription>
              {kind === "environment"
                ? "Stores an opaque value for injection into an environment variable; processes in that environment receive it. Multiline values such as SSH private keys are preserved."
                : "Creates a revocable token that MCP servers and bots can reference, as a bearer token or in a header of their own, and that a model provider can send in an extra header. Make it retrievable to assign it to an environment too."}
            </FieldDescription>
          </Field>
          {kind === "token" && (
            <Field className="rounded-lg border bg-muted/15 p-3">
              <label className="flex items-start gap-3">
                <Checkbox
                  checked={retrievable}
                  onCheckedChange={(checked) => setRetrievable(checked === true)}
                  aria-label="Allow environments and trusted services to retrieve this credential"
                />
                <span className="grid gap-1">
                  <span className="text-sm font-medium">Retrievable by environments and trusted services</span>
                  <span className="text-xs text-muted-foreground">
                    Required to assign the token to an environment, whose processes receive the
                    plaintext, and for Bot webhook signatures and authenticated HTTP polls, where
                    trusted service workers lease it into memory; every lease is audited. This
                    choice cannot be changed later.
                  </span>
                </span>
              </label>
            </Field>
          )}
          <Field>
            <FieldLabel htmlFor="secret-name">Display name</FieldLabel>
            <Input
              id="secret-name"
              value={displayName}
              onChange={(event) => setDisplayName(event.target.value)}
              placeholder={kind === "environment" ? "px-dev SSH private key" : "GitHub deploy token"}
              autoFocus
            />
          </Field>
          {/* Keyed by type: changing the type clears the ID and closes its field. */}
          <SettingsDisclosure
            key={kind}
            summary={grantId.trim() ? `Credential ID ${grantId.trim()}` : "Generated credential ID"}
            action="Change"
            label="Change credential ID"
            forceOpen={Boolean(error) && idConflict !== undefined}
          >
            <Field>
              <FieldLabel htmlFor="secret-grant-id">Custom credential ID</FieldLabel>
              <Input
                id="secret-grant-id"
                value={grantId}
                onChange={(event) => {
                  setGrantId(event.target.value);
                  setError(null);
                }}
                placeholder="Generated automatically when blank"
                className="font-mono"
              />
              <FieldDescription>
                Useful for automation and stable references. It must be unique and cannot be
                changed or reused after this credential is revoked.
              </FieldDescription>
            </Field>
          </SettingsDisclosure>
          <Field>
            <FieldLabel htmlFor="secret-value">Secret value</FieldLabel>
            {kind === "environment" ? (
              <Textarea
                id="secret-value"
                value={secret}
                onChange={(event) => setSecret(event.target.value)}
                autoComplete="off"
                spellCheck={false}
                className="min-h-36 resize-y font-mono"
                placeholder="Paste the value exactly, including any line breaks"
              />
            ) : (
              <Input
                id="secret-value"
                type="password"
                value={secret}
                onChange={(event) => setSecret(event.target.value)}
                autoComplete="new-password"
                spellCheck={false}
                className="font-mono"
              />
            )}
            <FieldDescription>
              {kind === "environment"
                ? "Line breaks and surrounding whitespace are preserved exactly. The value is cleared from this form after creation."
                : "Whitespace is preserved. Paste the value exactly as issued."}
            </FieldDescription>
          </Field>
          {error && <p className="text-sm text-destructive">{error}</p>}
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => {
                onOpenChange(false);
                reset();
              }}
            >
              Cancel
            </Button>
            <Button type="submit" disabled={create.isPending}>
              {create.isPending ? "Encrypting…" : "Add credential"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

/// The quiet row marker for a token credential declared without its value.
export function NoValueChip() {
  return (
    <Badge variant="outline" className="border-warning/40 bg-warning/15 font-normal text-(--note-warning-title)">
      No value yet
    </Badge>
  );
}

/// The credentials that were declared without a value, each with where it is
/// used and a way to set it, above the list so nobody has to look for them.
function NeedsValueCallout({
  grants,
  usedBy,
  onSetValue,
}: {
  grants: SecretGrant[];
  usedBy: (grant: SecretGrant) => string[];
  onSetValue: (grant: SecretGrant) => void;
}) {
  const title = grants.length === 1 ? "1 credential needs a value" : `${grants.length} credentials need a value`;
  return (
    <InfoBox tone="warning" title={title} className="mb-4">
      <p>Anything that uses one fails until its value is set.</p>
      <ul className="mt-2 grid gap-2">
        {grants.map((grant) => {
          const users = usedBy(grant);
          return (
            <li key={grant.grantId} className="flex flex-wrap items-center gap-x-3 gap-y-1">
              <div className="grid min-w-0 flex-1 gap-0.5">
                <span className="font-medium text-foreground">
                  {credentialName(grant)}
                  {grant.displayName && (
                    <span className="ml-1.5 font-mono font-normal text-muted-foreground">{grant.grantId}</span>
                  )}
                </span>
                {users.length > 0 && <span className="text-muted-foreground">Used by: {users.join(", ")}</span>}
              </div>
              <Button size="xs" aria-label={`Set value of ${credentialName(grant)}`} onClick={() => onSetValue(grant)}>
                Set value
              </Button>
            </li>
          );
        })}
      </ul>
    </InfoBox>
  );
}

function valueActionLabel(grant: SecretGrant): string {
  return credentialNeedsValue(grant) ? "Set value" : "Replace value";
}

/// Active tokens and environment secrets take a new value in place; OAuth and
/// GitHub App credentials renew themselves or reconnect instead.
export function isReplaceable(grant: Pick<SecretGrant, "providerKind" | "status">): boolean {
  return grant.providerKind === "staticToken" && grant.status === "active";
}

function ReplaceValueDialog({
  universeId,
  grant,
  onOpenChange,
  onReplaced,
}: {
  universeId: string;
  grant: SecretGrant | null;
  onOpenChange: (open: boolean) => void;
  onReplaced: () => void;
}) {
  const [value, setValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const environment = grant?.providerId === "environment-secret";
  // A credential declared without a value gets its first one: nothing old is
  // replaced, and what uses it starts working.
  const setting = grant !== null && credentialNeedsValue(grant);
  const replace = useMutation<SecretGrant, Error, void>({
    mutationFn: () =>
      api<SecretGrant>(
        "POST",
        `/api/ui/universes/${universeId}/secrets/grants/${encodeURIComponent(grant!.grantId)}/replace`,
        { value },
      ),
    onSuccess: () => {
      setValue("");
      onReplaced();
      onOpenChange(false);
    },
    onError: (reason) => setError(reason.message),
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!value) {
      setError(setting ? "a value is required" : "a new value is required");
      return;
    }
    replace.mutate();
  };
  return (
    <Dialog open={grant !== null} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[90vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>{setting ? "Set value" : "Replace value"}</DialogTitle>
          {setting ? (
            <DialogDescription>
              {grant?.displayName ?? grant?.grantId}{" "}
              (<span className="font-mono text-xs">{grant?.grantId}</span>) has no value yet. MCP
              servers, bot triggers and environment variables using it start working on their next
              request or process. The value is never shown again.
            </DialogDescription>
          ) : (
            <DialogDescription>
              {grant?.displayName ?? grant?.grantId} keeps its ID{" "}
              <span className="font-mono text-xs">{grant?.grantId}</span>, so MCP servers, bot
              triggers and environment variables using it switch to the new value on their next
              request or process. Processes already running keep the old value. The old value is
              deleted and the new one is never shown again.
            </DialogDescription>
          )}
        </DialogHeader>
        <form onSubmit={submit} className="grid gap-4">
          <Field>
            <FieldLabel htmlFor="replace-value">{setting ? "Value" : "New value"}</FieldLabel>
            {environment ? (
              <Textarea
                id="replace-value"
                value={value}
                onChange={(event) => {
                  setValue(event.target.value);
                  setError(null);
                }}
                autoComplete="off"
                spellCheck={false}
                className="min-h-36 resize-y font-mono"
                placeholder="Paste the value exactly, including any line breaks"
                autoFocus
              />
            ) : (
              <Input
                id="replace-value"
                type="password"
                value={value}
                onChange={(event) => {
                  setValue(event.target.value);
                  setError(null);
                }}
                autoComplete="new-password"
                spellCheck={false}
                className="font-mono"
                autoFocus
              />
            )}
          </Field>
          {error && <p className="text-sm text-destructive">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" disabled={replace.isPending}>
              {replace.isPending ? "Encrypting…" : setting ? "Set value" : "Replace value"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

function credentialIdConflictMessage(grant: SecretGrant): string {
  return grant.status === "revoked"
    ? `Credential ID "${grant.grantId}" belongs to a revoked access credential and cannot be reused. Leave it blank to generate a new ID or choose another.`
    : `Credential ID "${grant.grantId}" already belongs to a ${grant.status} access credential. Leave it blank to generate a new ID or choose another.`;
}

function GrantStatusBadge({ status }: { status: SecretGrant["status"] }) {
  if (status === "active") {
    return <Badge variant="secondary">active</Badge>;
  }
  if (status === "needsReauth" || status === "failed") {
    return (
      <Badge variant="outline" className="border-destructive/50 text-destructive">
        {status === "needsReauth" ? "needs reauth" : status}
      </Badge>
    );
  }
  return <Badge variant="outline">revoked</Badge>;
}

/// What created a grant, for the list tag; null for plain tokens and secrets.
function managedBy(grant: SecretGrant): string | null {
  return grant.providerKind === "gitHubApp" ? "GitHub App" : null;
}

function grantTypeLabel(grant: SecretGrant): string {
  if (grant.providerId === "environment-secret") return "Environment secret";
  if (grant.providerKind === "staticToken") return "Token";
  if (grant.hasRefreshToken) return "OAuth (refreshable)";
  return grant.providerKind;
}

function formatTimestamp(timestampMs: number): string {
  if (!timestampMs) return "—";
  return new Intl.DateTimeFormat(undefined, {
    dateStyle: "medium",
    timeStyle: "short",
  }).format(new Date(timestampMs));
}
