import { HelpMenu } from "@/components/ui/help-menu";
import { helpTarget } from "@/components/ui/help-target";
import { useActionPermissions } from "@/lib/permissions";
import { ConfirmDangerButton } from "@/components/confirm-danger-button";
import { ResourceIdentityCell, ResourceRow, ResourceStatus, ResourceTable, ResourceValue } from "@/components/resource-table";
import { ResourceActions, ResourceDetail, ResourceDetailsDialog, ResourceDetailsGrid } from "@/components/resource-details-dialog";
import { mcpServerStatus, resourceTimestamp } from "@/lib/resource-status";
import { ReadError } from "@/components/read-error";
import { McpToolPicker } from "@/components/mcp/tool-picker";
import { useMcpToolDiscoverySource } from "@/lib/mcp/tool-discovery";
import { useEffect, useRef, useState, type FormEvent } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { slugify } from "@lightspeed-ai/platform-shared";
import { AddIcon, LoadingIcon, McpServerIcon, NewTabIcon, RetryIcon, SignInIcon, SuccessIcon } from "@/icons";
import {
  api,
  type CredentialOption,
  type McpOAuthFlow,
  type McpOAuthFlowStart,
  type McpServer,
  type McpServerAuthDiscovery,
} from "@/api";
import { RequestHeaderEditor, headerCredentialOptions } from "@/components/request-headers";
import {
  MCP_SERVER_HEADER_OWNER,
  requestHeaderRows,
  requestHeadersInput,
  type RequestHeader,
  type RequestHeaderRow,
} from "@/lib/request-headers";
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
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Label } from "@/components/ui/label";
import { SettingsDisclosure, SettingsGroup } from "@/components/ui/settings-disclosure";
import { Switch } from "@/components/ui/switch";
import { Input } from "@/components/ui/input";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { TableCell } from "@/components/ui/table";
import { EmptyState, LoadingNote, PageHeader, UniverseNotFound } from "@/components/page";
import { ProgressSteps } from "@/components/ui/progress-steps";
import { useActiveUniverse } from "@/lib/universes";
import { credentialValueSuffix, mcpServerCredentialIds, referencedCredentialsNeedingValue } from "@/lib/credential-value";
import { MissingCredentialValueNotes } from "@/components/credential-value-note";
import {
  credentialOptionValue,
  credentialReferenceInput,
  credentialSelectValue,
  matchingCredentialOption,
  pickCredentialReference,
  unlistedCredentialLabel,
  type CredentialReference,
} from "@/lib/credential-reference";
import { sharedSuffix, useUniverseVaults, withVaultNames } from "@/lib/vaults";
import { useTemplateOwnership } from "@/lib/templates";
import { TemplateOwnedNote, TemplateOwnerBadge } from "@/components/templates/template-owner";
import type { TemplateOwnedResource } from "@lightspeed-ai/platform-shared";

const MCP_CREATE_STEPS = [
  { id: 1 as const, label: "Server" },
  { id: 2 as const, label: "Connection" },
];

/// U5a: the universe's MCP server registry — what the profile editor's
/// server picker links against. Full-document saves mirror the engine's
/// put-with-revision catalog semantics.
export function McpServersPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const permissions = useActionPermissions(universe?.id);

  if (isLoading) {
    return <LoadingNote />;
  }
  if (!universe || !permissions.can("read")) {
    return <UniverseNotFound handle={handle} />;
  }

  return <ServerList key={universe.id} universeId={universe.id} ownVaultId={universe.lightspeedUniverseId} />;
}

const APPROVALS = ["always", "never"] as const;

/// `ownVaultId` is the id of the universe's own vault, which is the
/// universe's runtime id: a credential in any other vault is a shared one.
function ServerList({ universeId, ownVaultId }: { universeId: string; ownVaultId: string }) {
  const writable = useActionPermissions(universeId).can("configureResource");
  const queryClient = useQueryClient();
  const servers = useQuery({
    queryKey: ["mcp-servers", universeId],
    queryFn: () => api<McpServer[]>("GET", `/api/ui/universes/${universeId}/mcp-servers`),
  });
  const credentialList = useQuery({
    queryKey: ["credentials", universeId],
    queryFn: () => api<CredentialOption[]>("GET", `/api/ui/universes/${universeId}/credentials`),
  });
  // The list includes credentials of the shared vaults this universe uses;
  // those are labelled with their vault.
  const hasShared = (credentialList.data ?? []).some((credential) => credential.vault && credential.vault !== ownVaultId);
  const vaults = useUniverseVaults(universeId, hasShared);
  const credentials = {
    ...credentialList,
    data: credentialList.data && withVaultNames(credentialList.data, vaults.data),
  };
  const invalidate = () => queryClient.invalidateQueries({ queryKey: ["mcp-servers", universeId] });
  const ownership = useTemplateOwnership(universeId);
  const [createOpen, setCreateOpen] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const detailsTriggerRef = useRef<HTMLElement | null>(null);
  const [oauthServer, setOAuthServer] = useState<McpServer | null>(null);
  const selected = servers.data?.find((server) => server.serverId === selectedId);
  const rows = (servers.data ?? []).slice().sort((a, b) =>
    serverName(a).localeCompare(serverName(b)) || a.serverId.localeCompare(b.serverId),
  );
  const changed = () => {
    void invalidate();
    void queryClient.invalidateQueries({ queryKey: ["credentials", universeId] });
  };

  return (
    <>
      <PageHeader title="MCP servers" description="Remote tools available to profiles and sessions in this universe."
        actions={writable && <Button onClick={() => setCreateOpen(true)}><AddIcon data-icon="inline-start" />Add server</Button>} />
      {servers.isLoading && <LoadingNote />}
      {servers.error && <ReadError error={servers.error} loading={!servers.data} prefix="MCP servers unavailable" />}
      {credentials.error && <ReadError error={credentials.error} loading={!credentials.data} prefix="Access credentials unavailable" />}
      {servers.data && rows.length === 0 && (
        <EmptyState icon={McpServerIcon} title="No MCP servers yet">
          Connect a remote tool server, then make its tools available to profiles and sessions.
        </EmptyState>
      )}
      {rows.length > 0 && (
        <ResourceTable label="MCP servers" columns={["Server", "URL", "Authentication", "Status"]}>
          {rows.map((server) => (
            <ResourceRow key={server.serverId} name={serverName(server)} onOpen={(trigger) => {
              detailsTriggerRef.current = trigger;
              setSelectedId(server.serverId);
            }}>
              <ResourceIdentityCell name={serverName(server)} subtitle={server.serverId} mono compactDescription={server.serverUrl}
                badge={<TemplateOwnerBadge owner={ownership.owner("mcpServer", server.serverId)} className="mt-0.5" />} />
              <TableCell className="hidden max-w-64 sm:table-cell"><ResourceValue mono>{server.serverUrl}</ResourceValue></TableCell>
              <TableCell className="hidden max-w-56 sm:table-cell"><ResourceValue
                description={server.authPolicy.type.startsWith("optional") ? "Optional" : server.authPolicy.type.startsWith("required") ? "Required" : undefined}>
                {mcpAuthenticationSummary(server)}
              </ResourceValue></TableCell>
              <TableCell><ResourceStatus status={mcpServerStatus(server)} /></TableCell>
            </ResourceRow>
          ))}
        </ResourceTable>
      )}
      <ResourceDetailsDialog open={selected !== undefined}
        onOpenChange={(open) => { if (!open) setSelectedId(null); }}
        title={selected ? serverName(selected) : "MCP server"}
        description={selected?.description || "Connection settings and tool access."} finalFocus={detailsTriggerRef}>
        {selected && <ServerDetails key={selected.serverId} universeId={universeId} server={selected} owner={ownership.owner("mcpServer", selected.serverId)}
          credentials={credentials.data ?? []} credentialsLoading={credentials.isLoading}
          onChanged={changed} onDeleted={() => setSelectedId(null)} />}
      </ResourceDetailsDialog>
      {writable && <ServerDialog key={createOpen ? "create-open" : "create-closed"}
        universeId={universeId} open={createOpen} server={null}
        credentials={credentials.data ?? []} credentialsLoading={credentials.isLoading}
        onOpenChange={setCreateOpen} onDone={(server, connectOAuth) => {
          changed();
          if (connectOAuth) setOAuthServer(server);
        }} />}
      <OAuthDialog key={oauthServer?.serverId ?? "closed"} universeId={universeId}
        server={writable ? oauthServer : null} onOpenChange={(open) => { if (!open) setOAuthServer(null); }} onDone={changed} />
    </>
  );
}

function serverName(server: McpServer) {
  return server.displayName?.trim() || server.serverId;
}

function ServerDetails({ universeId, server, owner, credentials, credentialsLoading, onChanged, onDeleted }: {
  universeId: string;
  server: McpServer;
  owner?: TemplateOwnedResource;
  credentials: CredentialOption[];
  credentialsLoading: boolean;
  onChanged: () => void;
  onDeleted: () => void;
}) {
  const writable = useActionPermissions(universeId).can("configureResource");
  // A server a template manages is changed in the template. Signing in
  // stays possible: it connects a credential and changes nothing else.
  const editable = writable && !owner;
  const [editing, setEditing] = useState<McpServer | null>(null);
  const [oauthOpen, setOAuthOpen] = useState(false);
  const remove = useMutation({
    mutationFn: () => api("DELETE", `/api/ui/universes/${universeId}/mcp-servers/${encodeURIComponent(server.serverId)}`),
    onSuccess: () => { onChanged(); onDeleted(); },
  });
  const credential = server.credential ? matchingCredentialOption(credentials, server.credential) : undefined;
  const needingValue = referencedCredentialsNeedingValue(mcpServerCredentialIds(server), credentials);
  return (
    <>
      <TemplateOwnedNote owner={owner} />
      <MissingCredentialValueNotes universeId={universeId} credentials={needingValue} />
      <ResourceDetailsGrid>
        <ResourceDetail label="Server ID" mono>{server.serverId}</ResourceDetail>
        <ResourceDetail label="Status"><ResourceStatus status={mcpServerStatus(server)} /></ResourceDetail>
        <ResourceDetail label="URL" mono>{server.serverUrl}</ResourceDetail>
        <ResourceDetail label="Authentication">{mcpHasCredentialHeader(server.headers) && server.authPolicy.type === "none" ? "Credential in request headers" : authPolicyLabel(server.authPolicy.type)}</ResourceDetail>
        {server.authPolicy.type !== "none" && <ResourceDetail label="Credential">
          {credential ? credentialLabel(credential) : server.credential?.credentialId ?? "No credential connected"}
        </ResourceDetail>}
        {Object.keys(server.headers ?? {}).length > 0 && <ResourceDetail label="Request headers">
          <ul className="grid gap-1">
            {Object.entries(server.headers ?? {}).map(([name, header]) => (
              <li key={name} className="break-words [overflow-wrap:anywhere]">
                <span className="font-mono">{name}</span>
                {": "}
                {header.type === "literal"
                  ? <span className="font-mono">{header.value}</span>
                  : <span>credential {headerReferenceLabel(credentials, header)}</span>}
              </li>
            ))}
          </ul>
        </ResourceDetail>}
        <ResourceDetail label="Connection handled by">{server.execution === "runtime" ? "Lightspeed" : "Model provider"}</ResourceDetail>
        <ResourceDetail label="Tool access">{server.allowedTools?.length ? `${server.allowedTools.length} selected tools` : "All advertised tools"}</ResourceDetail>
        <ResourceDetail label="Approval">{server.approval === "always" ? "Ask before each call" : "No approval required"}</ResourceDetail>
        {server.execution === "runtime" && <ResourceDetail label="Tool discovery">{server.exposure === "search" ? "Search when needed" : "Available directly"}</ResourceDetail>}
        <ResourceDetail label="Private network">{server.allowPrivateNetwork ? "Allowed" : "Blocked"}</ResourceDetail>
        <ResourceDetail label="Created">{resourceTimestamp(server.createdAtMs)}</ResourceDetail>
        <ResourceDetail label="Updated">{resourceTimestamp(server.updatedAtMs)}</ResourceDetail>
      </ResourceDetailsGrid>
      {Boolean(server.allowedTools?.length) && (
        <details className="rounded-lg border p-4">
          <summary className="cursor-action text-sm font-medium">View selected tools</summary>
          <ul className="mt-3 grid max-h-64 gap-2 overflow-y-auto">
            {server.allowedTools!.slice().sort((a, b) => a.localeCompare(b)).map((tool) => <li key={tool} className="break-words font-mono text-xs [overflow-wrap:anywhere]">{tool}</li>)}
          </ul>
        </details>
      )}
      {writable && (editable || isOAuthPolicy(server.authPolicy.type)) && <ResourceActions>
        {editable && <ConfirmDangerButton label="Delete server" title={`Delete ${serverName(server)}?`}
          description={<>Sessions and profiles attaching <code>{server.serverId}</code> keep working without it: their next run leaves its tools out and tells the model why.</>}
          pending={remove.isPending} onConfirm={() => remove.mutateAsync()} />}
        <div className="ml-auto flex flex-wrap gap-2">
          {isOAuthPolicy(server.authPolicy.type) && <Button variant="outline" size="sm" onClick={() => setOAuthOpen(true)}>
            <SignInIcon data-icon="inline-start" />{server.credential ? "Reconnect" : "Connect"}
          </Button>}
          {editable && <Button size="sm" onClick={() => setEditing(server)}>Edit server</Button>}
        </div>
      </ResourceActions>}
      <ServerDialog key={`edit-${editing?.serverId ?? "closed"}`} universeId={universeId}
        open={editable && editing !== null} server={editable ? editing : null}
        credentials={credentials} credentialsLoading={credentialsLoading}
        onOpenChange={(open) => { if (!open) setEditing(null); }} onDone={(_saved, connectOAuth) => {
          onChanged();
          if (connectOAuth) setOAuthOpen(true);
        }} />
      <OAuthDialog key={oauthOpen ? "open" : "closed"} universeId={universeId}
        server={writable && oauthOpen ? server : null} onOpenChange={setOAuthOpen} onDone={onChanged} />
    </>
  );
}

export function mcpHasCredentialHeader(headers: McpServer["headers"]): boolean {
  return Object.values(headers ?? {}).some((header) => header.type === "credential");
}

/// The table's one-word answer to how a server authenticates. A server whose
/// only credential travels in a custom header is not unauthenticated.
export function mcpAuthenticationSummary(server: Pick<McpServer, "authPolicy" | "headers">): string {
  const kind = mcpAuthKind(server.authPolicy.type);
  if (kind === "oauth") return "OAuth";
  if (kind === "bearer") return "Bearer token";
  return mcpHasCredentialHeader(server.headers) ? "Request headers" : "No authentication";
}

function authPolicyLabel(type: string): string {
  switch (type) {
    case "none":
      return "No authentication";
    case "optionalBearer":
      return "Bearer token (optional)";
    case "requiredBearer":
      return "Bearer token (required)";
    case "optionalOAuth":
      return "OAuth (optional)";
    case "requiredOAuth":
      return "OAuth (required)";
    default:
      return type;
  }
}

/// One dialog for both modes: `server === null` creates; otherwise edits by
/// replacing the loaded document with its revision as the CAS guard.
type McpAuthKind = "none" | "bearer" | "oauth";

function ServerDialog({
  universeId,
  open,
  server,
  credentials,
  credentialsLoading,
  onOpenChange,
  onDone,
}: {
  universeId: string;
  open: boolean;
  server: McpServer | null;
  credentials: CredentialOption[];
  credentialsLoading: boolean;
  onOpenChange: (open: boolean) => void;
  onDone: (server: McpServer, connectOAuth: boolean) => void;
}) {
  const editing = server !== null;
  const scope = useRef<HTMLDivElement>(null);
  const [step, setStep] = useState<1 | 2>(editing ? 2 : 1);
  const [displayName, setDisplayName] = useState(server?.displayName ?? "");
  const [serverId, setServerId] = useState(server?.serverId ?? "");
  const [idTouched, setIdTouched] = useState(false);
  const [serverUrl, setServerUrl] = useState(server?.serverUrl ?? "");
  const [execution, setExecution] = useState<McpServer["execution"]>(
    server?.execution ?? "runtime",
  );
  const [exposure, setExposure] = useState<McpServer["exposure"]>(
    server?.exposure ?? "inject",
  );
  const [allowPrivateNetwork, setAllowPrivateNetwork] = useState(
    server?.allowPrivateNetwork ?? false,
  );
  const [approval, setApproval] = useState<string>(
    server?.approval ?? "never",
  );
  const [allowedTools, setAllowedTools] = useState<string[] | undefined>(server?.allowedTools ?? undefined);
  const toolDiscoverySource = useMcpToolDiscoverySource(universeId);
  const [description, setDescription] = useState(server?.description ?? "");
  const [authPolicy, setAuthPolicy] = useState<string>(server?.authPolicy.type ?? "none");
  const [authTouched, setAuthTouched] = useState(Boolean(server));
  const [oauthResource, setOAuthResource] = useState(
    oauthPolicyString(server?.authPolicy, "resource"),
  );
  const [oauthScopes, setOAuthScopes] = useState(
    oauthPolicyScopes(server?.authPolicy).join(", "),
  );
  const [oauthMetadataUrl, setOAuthMetadataUrl] = useState(
    oauthPolicyString(server?.authPolicy, "protected_resource_metadata_url"),
  );
  const [oauthAuthorizationServer, setOAuthAuthorizationServer] = useState(
    oauthPolicyString(server?.authPolicy, "authorization_server"),
  );
  // The whole stored reference, so a save keeps the vault holding the credential
  // until the user picks a different credential.
  const [credential, setCredential] = useState<CredentialReference | null>(
    server?.credential ? { credentialId: server.credential.credentialId, vault: server.credential.vault ?? null } : null,
  );
  const credentialId = credential?.credentialId ?? "";
  const [headerRows, setHeaderRows] = useState<RequestHeaderRow[]>(() => requestHeaderRows(server?.headers));
  const [status, setStatus] = useState<McpServer["status"]>(server?.status ?? "active");
  const [discovery, setDiscovery] = useState<McpServerAuthDiscovery | null>(null);
  const [lastProbedUrl, setLastProbedUrl] = useState("");
  const [error, setError] = useState<string | null>(null);

  const authKind = mcpAuthKind(authPolicy);
  const compatibleCredentials = credentials
    .filter((credential) => mcpCredentialCompatible(authPolicy, credential.providerKind))
    .slice()
    .sort((left, right) => credentialLabel(left).localeCompare(credentialLabel(right)));
  const boundCredentialAvailable = credential !== null &&
    matchingCredentialOption(compatibleCredentials, credential) !== undefined;
  const currentOAuthScopes = oauthScopes.split(",").map((scope) => scope.trim()).filter(Boolean);
  const headerCredentials = headerCredentialOptions(credentials);
  const headerInput = requestHeadersInput(MCP_SERVER_HEADER_OWNER, headerRows);
  const connectionSettingsDirty = Boolean(server && (
    serverUrl.trim() !== server.serverUrl ||
    authPolicy !== server.authPolicy.type ||
    credentialId !== (server.credential?.credentialId ?? "") ||
    (credential?.vault ?? null) !== (server.credential?.vault ?? null) ||
    status !== server.status ||
    allowPrivateNetwork !== server.allowPrivateNetwork ||
    JSON.stringify(headerInput.headers) !== JSON.stringify(requestHeadersInput(MCP_SERVER_HEADER_OWNER, requestHeaderRows(server.headers)).headers) ||
    (isOAuthPolicy(authPolicy) && (
      oauthResource.trim() !== oauthPolicyString(server.authPolicy, "resource") ||
      JSON.stringify(currentOAuthScopes) !== JSON.stringify(oauthPolicyScopes(server.authPolicy)) ||
      oauthMetadataUrl.trim() !== oauthPolicyString(server.authPolicy, "protected_resource_metadata_url") ||
      oauthAuthorizationServer.trim() !== oauthPolicyString(server.authPolicy, "authorization_server")
    ))
  ));
  const parsedTools = [...new Set((allowedTools ?? []).map((tool) => tool.trim()).filter(Boolean))]
    .sort((left, right) => left.localeCompare(right));

  const probe = useMutation({
    mutationFn: (url: string) => api<McpServerAuthDiscovery>(
      "POST",
      `/api/ui/universes/${universeId}/mcp-servers/discover-auth`,
      { serverUrl: url },
    ),
    onSuccess: (result, url) => {
      setDiscovery(result);
      setLastProbedUrl(url);
      if (result.oauth && !authTouched) {
        setAuthPolicy("requiredOAuth");
        setOAuthResource(result.oauth.resource);
      }
    },
    onError: (_probeError, url) => {
      setDiscovery(null);
      setLastProbedUrl(url);
    },
  });

  const discoverAuth = async () => {
    const url = serverUrl.trim();
    if (editing || !isValidMcpUrl(url) || url === lastProbedUrl || probe.isPending) return;
    try {
      await probe.mutateAsync(url);
    } catch {
      // Detection is advisory. Step two always keeps the manual choices.
    }
  };

  const save = useMutation({
    mutationFn: () => {
      const credentialInput = authPolicy === "none" || !credential?.credentialId
        ? null
        : { type: "credential" as const, ...credentialReferenceInput(credential) };
      const nextStatus = mcpServerStatusForCredential(
        authPolicy,
        editing ? status : "active",
        credentialId,
      );
      const policy = mcpAuthPolicyInput({
        type: authPolicy,
        serverUrl,
        resource: oauthResource,
        scopes: oauthScopes,
        metadataUrl: oauthMetadataUrl,
        authorizationServer: oauthAuthorizationServer,
      });
      if (!editing) {
        return api<McpServer>("POST", `/api/ui/universes/${universeId}/mcp-servers`, {
          serverId,
          serverUrl,
          defaultServerLabel: serverId,
          execution,
          exposure: execution === "runtime" ? exposure : "inject",
          approval: approval,
          allowPrivateNetwork,
          authPolicy: policy,
          credential: credentialInput,
          headers: headerInput.headers,
          status: nextStatus,
          displayName: displayName.trim(),
          ...(description.trim() ? { description: description.trim() } : {}),
          allowedTools: null,
        });
      }
      return api<McpServer>(
        "PUT",
        `/api/ui/universes/${universeId}/mcp-servers/${server.serverId}`,
        {
          serverId: server.serverId,
          serverUrl,
          defaultServerLabel: server.defaultServerLabel,
          execution,
          exposure: execution === "runtime" ? exposure : "inject",
          revision: server.revision,
          approval: approval,
          authPolicy: policy,
          credential: credentialInput,
          headers: headerInput.headers,
          status: nextStatus,
          displayName: displayName.trim() || null,
          description: description.trim() || null,
          allowedTools: allowedTools === undefined ? null : parsedTools,
          deferLoading: server.deferLoading ?? null,
          allowPrivateNetwork,
        },
      );
    },
    onSuccess: (savedServer) => {
      const connectOAuth = isOAuthPolicy(savedServer.authPolicy.type) &&
        !savedServer.credential;
      onOpenChange(false);
      onDone(savedServer, connectOAuth);
    },
    onError: (saveError) => setError(saveError.message),
  });

  const continueToConnection = async () => {
    if (!displayName.trim()) {
      setError("Give this server a name.");
      return;
    }
    if (!serverId.trim()) {
      setError("The server needs an ID.");
      return;
    }
    if (!isValidMcpUrl(serverUrl.trim())) {
      setError("Enter a valid http:// or https:// MCP server URL.");
      return;
    }
    setError(null);
    await discoverAuth();
    setStep(2);
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!editing && step === 1) {
      void continueToConnection();
      return;
    }
    const credentialError = mcpServerCredentialError(authPolicy, credentialId);
    if (credentialError) {
      setError(credentialError);
      return;
    }
    const headerError = headerInput.error ?? mcpHeadersExecutionError(execution, headerInput.headers);
    if (headerError) {
      setError(headerError);
      return;
    }
    if (editing && allowedTools !== undefined && parsedTools.length === 0) {
      setError("Select at least one tool, or choose all advertised tools.");
      return;
    }
    save.mutate();
  };

  const chooseAuth = (kind: McpAuthKind) => {
    setAuthTouched(true);
    setCredential(null);
    setAuthPolicy(kind === "oauth" ? "requiredOAuth" : kind === "bearer" ? "requiredBearer" : "none");
    if (kind === "oauth" && !oauthResource) {
      setOAuthResource(discovery?.oauth?.resource ?? serverUrl.trim());
    }
  };

  const discoveryCurrent = lastProbedUrl === serverUrl.trim();
  const detectedOAuth = discoveryCurrent ? discovery?.oauth : null;
  // The id is derived from the name; it opens on its own when it ends up empty.
  const idMissing = !editing && Boolean(error) && Boolean(displayName.trim()) && !serverId.trim();
  const customOAuthSettings = authKind !== "oauth" ? 0 : [
    oauthResource.trim() &&
      oauthResource.trim() !== serverUrl.trim() &&
      oauthResource.trim() !== (discovery?.oauth?.resource ?? ""),
    currentOAuthScopes.length > 0,
    oauthMetadataUrl.trim(),
    oauthAuthorizationServer.trim(),
  ].filter(Boolean).length;

  const serverFields = (
    <>
      <Field {...helpTarget({
        title: "Name the server",
        content: "Choose a name people will recognize in tool approvals. Profiles reference the server by its ID, which stays the same when you rename it.",
      })}>
        <FieldLabel htmlFor="mcp-name">Name</FieldLabel>
        <Input
          id="mcp-name"
          value={displayName}
          onChange={(event) => {
            setDisplayName(event.target.value);
            if (!editing) {
              if (!idTouched) setServerId(slugify(event.target.value));
              setError(null);
            }
          }}
          placeholder="GitHub"
          autoFocus={!editing}
        />
        {editing ? (
          <FieldDescription>
            Profiles reference it as <code className="font-mono">{server.serverId}</code>.
          </FieldDescription>
        ) : (
          <SettingsDisclosure
            summary={serverId ? (
              <>Profiles reference it as <code className="font-mono">{serverId}</code></>
            ) : (
              "Profiles reference the server by an id derived from this name"
            )}
            action="Change"
            label="Change server ID"
            forceOpen={idMissing}
          >
            <Field>
              <FieldLabel htmlFor="mcp-id">Server ID</FieldLabel>
              <Input
                id="mcp-id"
                value={serverId}
                onChange={(event) => {
                  setServerId(event.target.value);
                  setIdTouched(true);
                }}
                className="font-mono"
              />
              <FieldDescription>Stable identifier used by profiles and sessions.</FieldDescription>
            </Field>
          </SettingsDisclosure>
        )}
      </Field>
      <Field {...helpTarget({
        title: "Connect to the MCP endpoint",
        content: "Enter the full URL of the server’s MCP endpoint. When adding a server, continue to check how it expects you to sign in.",
      })}>
        <FieldLabel htmlFor="mcp-url">Server URL</FieldLabel>
        <Input
          id="mcp-url"
          value={serverUrl}
          onChange={(event) => {
            setServerUrl(event.target.value);
            if (editing) return;
            setDiscovery(null);
            setLastProbedUrl("");
            if (!authTouched) {
              setAuthPolicy("none");
              setOAuthResource("");
            }
            setError(null);
          }}
          onBlur={() => void discoverAuth()}
          placeholder="https://mcp.example.com/mcp"
          className="font-mono"
        />
        {!editing && (
          <AuthDiscoveryNote
            pending={probe.isPending}
            checked={discoveryCurrent}
            oauth={detectedOAuth}
            error={probe.error?.message}
          />
        )}
      </Field>
      <Field>
        <FieldLabel htmlFor="mcp-description">Description (optional)</FieldLabel>
        <Input
          id="mcp-description"
          value={description}
          onChange={(event) => setDescription(event.target.value)}
          placeholder="What this server offers"
        />
      </Field>
    </>
  );

  const connectionFields = (
    <>
      <Field {...helpTarget({
        title: "Choose how to sign in",
        content: "Use OAuth for an interactive sign-in or select a stored credential for a bearer token. Choose no authentication only for public servers or ones configured with a custom authentication header.",
      })}>
        <FieldLabel>Authentication</FieldLabel>
        {detectedOAuth && (
          <div className="mb-2 flex items-center gap-2 rounded-md border border-emerald-500/30 bg-emerald-500/5 px-3 py-2 text-sm text-emerald-700 dark:text-emerald-300">
            <SuccessIcon className="size-4" />
            OAuth sign-in detected from the server
          </div>
        )}
        <Select value={authKind} onValueChange={(value) => chooseAuth(value as McpAuthKind)}>
          <SelectTrigger className="w-full" aria-label="Authentication">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="none">No authentication</SelectItem>
            <SelectItem value="bearer">Bearer token</SelectItem>
            <SelectItem value="oauth">OAuth sign-in</SelectItem>
          </SelectContent>
        </Select>
        <FieldDescription>
          {authKind === "oauth"
            ? credentialId
              ? "An existing OAuth connection is selected."
              : "After saving, Lightspeed will open the provider sign-in and finish setup automatically."
            : authKind === "bearer"
              ? "Choose a universe credential to send as a bearer token."
              : Object.values(headerInput.headers).some((header) => header.type === "credential")
                ? "No Authorization header is sent; the server authenticates with the credentials in its request headers."
                : detectedOAuth
                  ? "The server advertises OAuth, so unauthenticated access may fail."
                  : "Use this for public MCP servers. For a server that takes its credential in a custom header, add it under Customize → Request headers."}
        </FieldDescription>
      </Field>

      {authKind === "bearer" && (
        <CredentialSelect
          credentials={compatibleCredentials}
          loading={credentialsLoading}
          value={credential}
          boundAvailable={boundCredentialAvailable}
          onChange={setCredential}
          emptyCopy="Create a token credential on the Credentials page, then return here."
        />
      )}
      {authKind === "oauth" && (
        <CredentialSelect
          credentials={compatibleCredentials}
          loading={credentialsLoading}
          value={credential}
          boundAvailable={boundCredentialAvailable}
          onChange={setCredential}
          emptyCopy="Leave blank to start a new OAuth sign-in after saving."
          optional
        />
      )}

      {editing ? (
        <McpToolPicker
          scope="server"
          serverId={server.serverId}
          revision={server.revision}
          source={toolDiscoverySource}
          value={allowedTools}
          onChange={setAllowedTools}
          discoveryDisabledReason={connectionSettingsDirty
            ? "Save connection or credential changes before loading its tools."
            : undefined}
        />
      ) : (
        <p className="text-xs text-muted-foreground">
          This server will initially allow every advertised tool. After adding it and completing any
          authentication, edit the server and select its allowed tools to restrict access.
        </p>
      )}

      <SettingsDisclosure
        summary={mcpConnectionSummary({
          execution,
          exposure,
          approval,
          allowPrivateNetwork,
          customOAuthSettings,
          customHeaders: Object.keys(headerInput.headers).length,
        })}
        action="Customize"
        label="Customize connection options"
        help={{
          title: "Review tool access",
          content: "Expand these settings to choose who calls tools, when to ask for approval and which headers to send. New servers initially allow every advertised tool.",
        }}
        contentClassName="gap-6"
      >
        <SettingsGroup title="Tools">
          <Field {...helpTarget({
            title: "Choose who calls the server",
            content: "Lightspeed can reach permitted private servers. Direct provider execution requires a public endpoint and a retried generation may repeat a tool call.",
          })}>
            <FieldLabel>Execution</FieldLabel>
            <Select
              value={execution}
              onValueChange={(value) => {
                setExecution(value as McpServer["execution"]);
                if (value === "provider") setExposure("inject");
              }}
            >
              <SelectTrigger className="w-full" aria-label="MCP execution">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="runtime">Lightspeed connects</SelectItem>
                <SelectItem value="provider">Model provider connects directly</SelectItem>
              </SelectContent>
            </Select>
            <FieldDescription>
              {execution === "runtime"
                ? "Works with private servers and every model. Credentials and tool traffic stay between Lightspeed and the server, and each call runs once."
                : "The model provider lists and calls the server directly. The endpoint must be publicly reachable, and a retried generation can run a tool again."}
            </FieldDescription>
          </Field>
          {execution === "runtime" && (
            <Field>
              <FieldLabel>Tool exposure</FieldLabel>
              <Select
                value={exposure}
                onValueChange={(value) => setExposure(value as McpServer["exposure"])}
              >
                <SelectTrigger className="w-full" aria-label="MCP tool exposure">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="inject">Show tools to the model up front</SelectItem>
                  <SelectItem value="search">Let the model search on demand</SelectItem>
                </SelectContent>
              </Select>
              <FieldDescription>
                {exposure === "search"
                  ? "Recommended for large or frequently changing servers. Only two stable search and call tools are shown up front."
                  : "Best for a small, stable inventory or a selected allowlist. The live tools are injected as ordinary function tools."}
              </FieldDescription>
            </Field>
          )}
          <Field {...helpTarget({
            title: "Review tool calls before execution",
            content: "Ask for approval when a tool can change data or take actions on your behalf. Separately, you can edit a saved server to restrict which tools are available.",
          })}>
            <FieldLabel>Tool approval</FieldLabel>
            <Select value={approval} onValueChange={(value) => setApproval(value as string)}>
              <SelectTrigger className="w-full" aria-label="Tool approval">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {APPROVALS.map((value) => (
                  <SelectItem key={value} value={value}>{approvalLabel(value)}</SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
        </SettingsGroup>
        <SettingsGroup title="Request headers">
          <RequestHeaderEditor
            owner={MCP_SERVER_HEADER_OWNER}
            rows={headerRows}
            credentials={headerCredentials}
            loading={credentialsLoading}
            onChange={(rows) => {
              setHeaderRows(rows);
              setError(null);
            }}
            description="Sent with every request to this server, alongside its authentication."
            note={execution === "provider" ? "Custom headers need Lightspeed to connect." : undefined}
            namePlaceholder="X-Upstream-Token"
          />
        </SettingsGroup>
        <SettingsGroup title="Network">
          <Label className="flex items-start gap-3 font-normal">
            <Checkbox
              checked={allowPrivateNetwork}
              onCheckedChange={(checked) => setAllowPrivateNetwork(checked === true)}
            />
            <span>
              <span className="block text-sm font-medium">Allow private-network egress</span>
              <span className="block text-xs text-muted-foreground">
                Enables live discovery and execution by Lightspeed only for hosts or CIDRs in the deployment-level MCP private-network allowlist.
              </span>
            </span>
          </Label>
        </SettingsGroup>
        {authKind === "oauth" && (
          <SettingsGroup title="OAuth">
            <Field>
              <FieldLabel htmlFor="mcp-oauth-resource">OAuth resource</FieldLabel>
              <Input
                id="mcp-oauth-resource"
                value={oauthResource}
                onChange={(event) => setOAuthResource(event.target.value)}
                placeholder={serverUrl}
                className="font-mono"
              />
            </Field>
            <Field>
              <FieldLabel htmlFor="mcp-oauth-scopes">Requested scopes</FieldLabel>
              <Input
                id="mcp-oauth-scopes"
                value={oauthScopes}
                onChange={(event) => setOAuthScopes(event.target.value)}
                placeholder="Use server defaults"
              />
              {discovery?.oauth?.scopesSupported.length ? (
                <FieldDescription>
                  Server advertises: {discovery.oauth.scopesSupported.join(", ")}. Add
                  scopes deliberately; discovery never expands consent.
                </FieldDescription>
              ) : null}
            </Field>
            <div className="grid gap-4 sm:grid-cols-2">
              <Field>
                <FieldLabel htmlFor="mcp-oauth-metadata">Resource metadata URL</FieldLabel>
                <Input
                  id="mcp-oauth-metadata"
                  value={oauthMetadataUrl}
                  onChange={(event) => setOAuthMetadataUrl(event.target.value)}
                  placeholder="Discover automatically"
                  className="font-mono"
                />
              </Field>
              <Field>
                <FieldLabel htmlFor="mcp-oauth-issuer">Authorization server</FieldLabel>
                <Input
                  id="mcp-oauth-issuer"
                  value={oauthAuthorizationServer}
                  onChange={(event) => setOAuthAuthorizationServer(event.target.value)}
                  placeholder="Discover automatically"
                  className="font-mono"
                />
              </Field>
            </div>
          </SettingsGroup>
        )}
      </SettingsDisclosure>
    </>
  );

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        ref={scope}
        className={`max-h-[min(92dvh,860px)] gap-0 p-0 sm:max-w-xl ${editing ? "grid-rows-[auto_minmax(0,1fr)_auto]" : "grid-rows-[auto_auto_minmax(0,1fr)_auto]"}`}
      >
        <DialogHeader className="border-b p-6 pr-24">
          <DialogTitle>{editing ? `Edit ${server.displayName || server.serverId}` : "Add MCP server"}</DialogTitle>
          <DialogDescription>
            {editing
              ? "Update how Lightspeed connects to this server."
              : step === 1
                ? "Start with the server address. Lightspeed will check how it expects you to connect."
                : "Confirm the connection. Everything else is optional."}
          </DialogDescription>
        </DialogHeader>

        {!editing && (
          <ProgressSteps
            steps={MCP_CREATE_STEPS}
            current={step}
            onSelect={setStep}
            label="MCP server creation progress"
          />
        )}

        <form onSubmit={submit} className="contents">
          <div className="grid min-h-0 content-start gap-5 overflow-y-auto p-6">
          {editing ? (
            <>
              <div className="flex items-start justify-between gap-4">
                <div className="grid min-w-0 gap-0.5">
                  <p className="truncate text-sm font-medium">{server.displayName || server.serverId}</p>
                  <p id="mcp-status" className="text-xs text-muted-foreground">
                    {mcpStatusText(status)}
                  </p>
                </div>
                <Switch
                  id="mcp-enabled"
                  aria-label="Enabled"
                  aria-describedby="mcp-status"
                  checked={status === "active"}
                  onCheckedChange={(checked) => setStatus(checked ? "active" : "disabled")}
                />
              </div>
              {serverFields}
              {connectionFields}
            </>
          ) : step === 1 ? (
            serverFields
          ) : (
            <>
              <div className="flex items-start justify-between gap-4 rounded-lg border bg-muted/15 p-3">
                <div className="min-w-0">
                  <p className="text-sm font-medium">{displayName}</p>
                  <p className="truncate font-mono text-xs text-muted-foreground">{serverUrl}</p>
                </div>
                <Button type="button" variant="ghost" size="sm" onClick={() => setStep(1)}>
                  Change
                </Button>
              </div>
              {connectionFields}
            </>
          )}
          </div>

          <div className="grid gap-2 border-t p-4">
          {error && <p className="text-sm text-destructive">{error}</p>}
          <DialogFooter>
            {!editing && step === 2 && (
              <Button type="button" variant="outline" onClick={() => setStep(1)}>Back</Button>
            )}
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" disabled={save.isPending || probe.isPending}>
              {save.isPending
                ? "Saving…"
                : !editing && step === 1
                  ? probe.isPending ? "Checking…" : "Continue"
                  : !credentialId && authKind === "oauth"
                    ? editing ? "Save and connect" : "Add and connect"
                    : editing ? "Save" : "Add server"}
            </Button>
          </DialogFooter>
          </div>
        </form>
        <HelpMenu scope={scope} manualTitle="MCP server setup" variant="ghost" className="absolute top-4 right-13" />
      </DialogContent>
    </Dialog>
  );
}

function AuthDiscoveryNote({
  pending,
  checked,
  oauth,
  error,
}: {
  pending: boolean;
  checked: boolean;
  oauth: McpServerAuthDiscovery["oauth"];
  error?: string;
}) {
  if (pending) {
    return (
      <FieldDescription className="flex items-center gap-1.5">
        <LoadingIcon className="size-3.5 animate-spin" /> Checking for OAuth sign-in…
      </FieldDescription>
    );
  }
  if (checked && oauth) {
    return (
      <FieldDescription className="flex items-center gap-1.5 text-emerald-700 dark:text-emerald-300">
        <SuccessIcon className="size-3.5" /> OAuth sign-in detected
      </FieldDescription>
    );
  }
  if (checked) {
    return (
      <FieldDescription>
        {error
          ? "Automatic detection was unavailable. You can choose authentication on the next step."
          : "No standard OAuth metadata was found. You can choose authentication on the next step."}
      </FieldDescription>
    );
  }
  return <FieldDescription>Lightspeed will check the server without saving it.</FieldDescription>;
}

function CredentialSelect({
  credentials,
  loading,
  value,
  boundAvailable,
  onChange,
  emptyCopy,
  optional = false,
}: {
  credentials: CredentialOption[];
  loading: boolean;
  value: CredentialReference | null;
  boundAvailable: boolean;
  onChange: (value: CredentialReference | null) => void;
  emptyCopy: string;
  optional?: boolean;
}) {
  const current = value?.credentialId ? value : null;
  return (
    <Field>
      <FieldLabel>Credential</FieldLabel>
      <Select
        value={current ? credentialSelectValue(credentials, current) : "none"}
        onValueChange={(next) => onChange(
          next === "none" || !next ? null : pickCredentialReference(credentials, current, next as string),
        )}
      >
        <SelectTrigger className="w-full" aria-label="Credential">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          <SelectItem value="none">{optional ? "Start a new sign-in" : "Choose a credential"}</SelectItem>
          {current && !boundAvailable && (
            <SelectItem value={credentialOptionValue(current)}>{unlistedCredentialLabel(credentials, current)}</SelectItem>
          )}
          {credentials.map((credential) => (
            <SelectItem key={credentialOptionValue(credential)} value={credentialOptionValue(credential)}>
              {credentialLabel(credential)}{credentialValueSuffix(credential)}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      <FieldDescription>
        {loading
          ? "Loading credentials…"
          : credentials.length === 0 && !current
            ? emptyCopy
            : optional
              ? "Reuse a compatible connection, or start a new sign-in."
              : "This credential will be used whenever the server is selected."}
      </FieldDescription>
    </Field>
  );
}

function OAuthDialog({
  universeId,
  server,
  onOpenChange,
  onDone,
}: {
  universeId: string;
  server: McpServer | null;
  onOpenChange: (open: boolean) => void;
  onDone: () => void;
}) {
  const [attempt, setAttempt] = useState<McpOAuthFlowStart | null>(null);
  const [authorizationOpened, setAuthorizationOpened] = useState(false);
  const started = useRef(false);
  // The sign-in whose completion has been reported, so `onDone` runs once each.
  const finished = useRef<string | null>(null);

  const start = useMutation({
    mutationFn: () => api<McpOAuthFlowStart>(
      "POST",
      `/api/ui/universes/${universeId}/mcp-servers/${server!.serverId}/oauth/start`,
      {},
    ),
    onSuccess: (nextAttempt) => setAttempt(nextAttempt),
  });
  const flow = useQuery({
    queryKey: ["mcp-oauth-flow", universeId, server?.serverId, attempt?.signInId],
    enabled: Boolean(server && attempt),
    queryFn: () => api<McpOAuthFlow>(
      "GET",
      `/api/ui/universes/${universeId}/mcp-servers/${server!.serverId}/oauth/sign-ins/${attempt!.signInId}`,
    ),
    refetchInterval: (query) => query.state.data?.status === "pending" ? 1_500 : false,
  });
  // The sign-in callback has already stored the credential and bound it.
  const connected = flow.data?.status === "completed";

  useEffect(() => {
    if (server && !started.current) {
      started.current = true;
      start.mutate();
    }
  }, [server?.serverId]);

  useEffect(() => {
    const current = flow.data;
    if (current?.status === "completed" && finished.current !== current.signInId) {
      finished.current = current.signInId;
      onDone();
    }
  }, [flow.data?.status, flow.data?.signInId]);

  const retry = () => {
    setAttempt(null);
    setAuthorizationOpened(false);
    start.reset();
    start.mutate();
  };

  const terminalError = flow.data?.status === "failed"
    ? flow.data.error || "The provider refused the sign-in."
    : flow.data?.status === "expired"
      ? "This sign-in attempt expired — start it again."
      : null;
  // A failed status poll is only fatal before any status arrived. Once a sign-in is
  // pending, polling continues and the open tab can still complete it, so a retry
  // would start a competing sign-in.
  const pollError = flow.data ? null : flow.error;
  const failure = terminalError || start.error?.message || pollError?.message;

  return (
    <Dialog open={server !== null} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Connect {server?.displayName ?? server?.serverId} with OAuth</DialogTitle>
          <DialogDescription>
            Sign in with the provider once; Lightspeed keeps the connection for this universe and
            every session that uses the server.
          </DialogDescription>
        </DialogHeader>

        {(start.isPending || (attempt && flow.isLoading)) && (
          <p className="flex items-center gap-2 text-sm text-muted-foreground">
            <LoadingIcon className="size-4 animate-spin" /> Preparing the sign-in…
          </p>
        )}
        {attempt && flow.data?.status === "pending" && (
          <div className="grid gap-3 rounded-lg border p-4">
            <p className="text-sm">
              Sign in with the provider in the tab that opens and approve access, then come back —
              this dialog finishes on its own.
            </p>
            <Button
              type="button"
              className="w-fit"
              onClick={() => {
                window.open(attempt.authorizeUrl, "_blank", "noopener,noreferrer");
                setAuthorizationOpened(true);
              }}
            >
              <NewTabIcon data-icon="inline-start" />
              {authorizationOpened ? "Open the sign-in again" : "Open the sign-in"}
            </Button>
            <p className="flex items-center gap-1.5 text-xs text-muted-foreground">
              <LoadingIcon className="size-3 animate-spin" /> Waiting for you to approve access…
            </p>
            {flow.error && (
              <p className="text-xs text-muted-foreground">
                Could not check the sign-in just now; still trying.
              </p>
            )}
          </div>
        )}
        {connected && server && (
          <div className="grid gap-1 rounded-lg border border-emerald-500/40 bg-emerald-500/5 p-4">
            <p className="text-sm font-medium">Connected</p>
            <p className="text-sm text-muted-foreground">
              {serverName(server)} is signed in; profiles that link it
              get its tools in their next sessions.
            </p>
          </div>
        )}
        {failure && (
          <div className="grid gap-3">
            <p className="text-sm text-destructive">{failure}</p>
            <Button type="button" variant="outline" className="w-fit" onClick={retry}>
              <RetryIcon data-icon="inline-start" />
              Try again
            </Button>
          </div>
        )}
        <DialogFooter>
          <Button type="button" variant={connected ? "default" : "outline"} onClick={() => onOpenChange(false)}>
            {connected ? "Done" : "Close"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function isOAuthPolicy(authPolicy: string): boolean {
  return authPolicy === "optionalOAuth" || authPolicy === "requiredOAuth";
}

export function mcpAuthKind(authPolicy: string): McpAuthKind {
  if (isOAuthPolicy(authPolicy)) return "oauth";
  if (authPolicy === "optionalBearer" || authPolicy === "requiredBearer") return "bearer";
  return "none";
}

export function isValidMcpUrl(value: string): boolean {
  try {
    const url = new URL(value);
    return (url.protocol === "http:" || url.protocol === "https:") &&
      Boolean(url.hostname) && !url.username && !url.password && !url.hash;
  } catch {
    return false;
  }
}

function approvalLabel(value: string): string {
  if (value === "always") return "Always require approval";
  return "Never require approval";
}

/// The closed connection options in words; every choice has a default, and a
/// changed one is named.
export function mcpConnectionSummary({
  execution,
  exposure,
  approval,
  allowPrivateNetwork,
  customOAuthSettings,
  customHeaders = 0,
}: {
  execution: McpServer["execution"];
  exposure: McpServer["exposure"];
  approval: string;
  allowPrivateNetwork: boolean;
  /** How many OAuth details differ from what discovery supplies. */
  customOAuthSettings: number;
  /** How many extra request headers are configured. */
  customHeaders?: number;
}): string {
  return [
    execution === "runtime" ? "Lightspeed connects" : "Model provider connects",
    execution === "runtime" &&
      (exposure === "search" ? "tools searched on demand" : "tools shown up front"),
    approval === "always" ? "approval: always ask" : "no approval",
    allowPrivateNetwork && "private network allowed",
    customHeaders > 0 && `${customHeaders} request ${customHeaders === 1 ? "header" : "headers"}`,
    customOAuthSettings > 0 &&
      `${customOAuthSettings} custom OAuth ${customOAuthSettings === 1 ? "setting" : "settings"}`,
  ]
    .filter(Boolean)
    .join(" · ");
}

function mcpStatusText(status: McpServer["status"]): string {
  switch (status) {
    case "active":
      return "Enabled. Profiles and sessions can link it.";
    case "needsAuthConfig":
      return "Needs a credential before sessions can link it; it activates once one is connected.";
    case "unverified":
      return "Unverified: enable it once you have confirmed the connection.";
    default:
      return "Disabled. It stays configured but cannot be newly attached, and sessions attaching it run without its tools until it is enabled.";
  }
}

export function mcpAuthPolicyInput({
  type,
  serverUrl,
  resource,
  scopes,
  metadataUrl,
  authorizationServer,
}: {
  type: string;
  serverUrl: string;
  resource: string;
  scopes: string;
  metadataUrl: string;
  authorizationServer: string;
}): McpServer["authPolicy"] {
  if (!isOAuthPolicy(type)) return { type };
  const scopesDefault = Array.from(new Set(
    scopes
      .split(",")
      .map((scope) => scope.trim())
      .filter(Boolean),
  ));
  // The runtime names the OAuth policy fields in snake_case on the wire.
  return {
    type,
    resource: resource.trim() || serverUrl.trim(),
    ...(scopesDefault.length > 0 ? { scopes_default: scopesDefault } : {}),
    ...(metadataUrl.trim()
      ? { protected_resource_metadata_url: metadataUrl.trim() }
      : {}),
    ...(authorizationServer.trim()
      ? { authorization_server: authorizationServer.trim() }
      : {}),
  };
}

function oauthPolicyString(
  policy: McpServer["authPolicy"] | undefined,
  field: string,
): string {
  const value = policy?.[field];
  return typeof value === "string" ? value : "";
}

function oauthPolicyScopes(policy: McpServer["authPolicy"] | undefined): string[] {
  const value = policy?.scopes_default;
  return Array.isArray(value) ? value.filter((scope): scope is string => typeof scope === "string") : [];
}

export function mcpCredentialCompatible(authPolicy: string, providerKind: string): boolean {
  if (authPolicy === "optionalBearer" || authPolicy === "requiredBearer") {
    return providerKind === "staticToken";
  }
  if (authPolicy === "optionalOAuth" || authPolicy === "requiredOAuth") {
    return providerKind === "mcpOAuth";
  }
  return false;
}

export function mcpServerCredentialError(
  authPolicy: string,
  credentialId: string,
): string | null {
  if (authPolicy === "none" && credentialId) {
    return "A server with no authentication policy cannot have an access credential.";
  }
  return null;
}

export function mcpServerStatusForCredential(
  authPolicy: string,
  status: McpServer["status"],
  credentialId: string,
): McpServer["status"] {
  const required = authPolicy === "requiredBearer" || authPolicy === "requiredOAuth";
  if (credentialId && status === "needsAuthConfig") return "active";
  if (!credentialId && required) return "needsAuthConfig";
  if (!required && status === "needsAuthConfig") return "active";
  return status;
}


function credentialLabel(credential: CredentialOption): string {
  const name = credential.displayName || credential.subjectHint || credential.credentialId;
  return `${name} (${credential.providerId})${sharedSuffix(credential.vaultName)}`;
}

export function mcpHeadersExecutionError(
  execution: McpServer["execution"],
  headers: Record<string, RequestHeader>,
): string | null {
  if (execution === "provider" && Object.keys(headers).length > 0) {
    return "Request headers need Lightspeed to connect. Choose “Lightspeed connects” or remove the headers.";
  }
  return null;
}

function headerReferenceLabel(credentials: CredentialOption[], reference: CredentialReference): string {
  const credential = matchingCredentialOption(credentials, reference);
  return credential ? credentialLabel(credential) : reference.credentialId;
}
