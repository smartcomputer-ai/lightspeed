import { useActionPermissions } from "@/lib/permissions";
import { useMcpToolDiscoverySource } from "@/lib/mcp/tool-discovery";
import { useQuery } from "@tanstack/react-query";
import { useMemo } from "react";
import { defaultModelChoiceLabel, useModelDefaults, useModelDiscovery } from "@/lib/model-defaults";
import { api, type ProfileSummary } from "@/api";
import { openEnvironmentsQuery } from "@/lib/environments";
import { useTemplateOwnership } from "@/lib/templates";
import type {
  McpServerOption,
  WorkspaceOption,
} from "@/components/session/session-config-editor";

/** Attachment choices for a session setup. */
export function useSessionConfigEditorOptions(
  universeId: string,
  enabled = true,
) {
  const servers = useQuery({
    queryKey: ["mcp-servers", universeId],
    queryFn: () => api<McpServerOption[]>("GET", `/api/ui/universes/${universeId}/mcp-servers`),
    enabled,
  });
  const workspaces = useQuery({
    queryKey: ["workspaces", universeId],
    queryFn: () =>
      api<WorkspaceOption[]>("GET", `/api/ui/universes/${universeId}/workspaces`),
    enabled,
  });
  const models = useModelDiscovery(universeId, enabled);
  const defaults = useModelDefaults(universeId, enabled);
  const profiles = useQuery({
    queryKey: ["profiles", universeId],
    queryFn: () => api<ProfileSummary[]>("GET", `/api/ui/universes/${universeId}/profiles`),
    enabled,
  });
  const environments = useQuery({ ...openEnvironmentsQuery(universeId), enabled });
  const permissions = useActionPermissions(enabled ? universeId : undefined);
  const mcpToolDiscovery = useMcpToolDiscoverySource(universeId);
  // A managed workspace is offered read only: the Platform refuses an edit
  // attachment of one.
  const ownership = useTemplateOwnership(enabled ? universeId : undefined);
  const managedWorkspaces = useMemo(() => workspaces.data?.map((workspace) => {
    const owner = ownership.workspaceOwner(workspace.workspaceId);
    return owner?.contents === "managed" ? { ...workspace, managedBy: owner } : workspace;
  }), [workspaces.data, ownership]);
  return {
    mcpServers: servers.data,
    workspaces: managedWorkspaces,
    workspacesLoading: workspaces.isLoading,
    models: models.data?.models,
    apiKinds: models.data?.apiKinds,
    defaultModelLabel: defaultModelChoiceLabel(defaults.data),
    /// The model a config that leaves the model unset runs with, for showing
    /// that model's defaults as placeholders.
    defaultModel: defaults.data?.agentRun ?? null,
    profiles: profiles.data,
    environments: environments.data,
    mcpToolDiscovery: permissions.can("configureResource") ? mcpToolDiscovery : undefined,
  };
}
