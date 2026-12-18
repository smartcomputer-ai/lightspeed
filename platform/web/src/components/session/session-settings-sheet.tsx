import { HelpMenu } from "@/components/ui/help-menu";
import { helpTarget } from "@/components/ui/help-target";
import { useActionPermissions, useSessionModelPermission } from "@/lib/permissions";
import { attachedEnvironments, isEnvironmentAttached } from "@/lib/sessions/resource-features";
import { useEffect, useRef, useState, type ReactNode } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  api,
  type Environment,
  type SessionInstructionState,
  type SessionView,
} from "@/api";
import { MetadataEditor } from "@/components/session/metadata-editor";
import { ExternalAgentSettings } from "./external-agent-settings";
import {
  SESSION_METADATA_DESCRIPTION,
  SESSION_RETENTION_DESCRIPTION,
  SessionRetentionField,
  useSessionDataDraft,
} from "./session-data-settings";
import { SetupEditorSection } from "@/components/session/setup-editor-section";
import {
  normalizeSessionConfig,
  SessionConfigEditor,
  workspaceAttachmentsError,
  workspaceAttachmentsFromConfig,
  type SessionConfig,
} from "@/components/session/session-config-editor";
import { Button } from "@/components/ui/button";
import { Textarea } from "@/components/ui/textarea";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { useSessionConfigEditorOptions } from "@/lib/sessions/editor-options";
import { environmentName, openEnvironmentsQuery } from "@/lib/environments";
import {
  hasSessionFeature,
  isActivatableEnvironmentStatus,
  resourceFeatureDisableReasons,
  selectableEnvironments,
} from "@/lib/sessions/resource-features";
import { controlledSessionOwnerLabel } from "@/lib/sessions/lifecycle-controller";

export function SessionSettingsFrame({
  open,
  onOpenChange,
  external,
  description,
  children,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  external: boolean;
  description: string;
  children: ReactNode;
}) {
  const scope = useRef<HTMLDivElement>(null);
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent ref={scope} className={external
        ? "max-h-[92dvh] grid-rows-[auto_minmax(0,1fr)] gap-0 p-0 sm:max-w-xl"
        : "h-[min(92dvh,900px)] grid-rows-[auto_minmax(0,1fr)_auto] gap-0 p-0 sm:max-w-5xl"}>
        <DialogHeader className="border-b p-6 pr-24">
          <DialogTitle>Session settings</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        {children}
        <HelpMenu scope={scope} manualTitle="Session settings" variant="ghost" className="absolute top-4 right-13" />
      </DialogContent>
    </Dialog>
  );
}

export function SessionSettingsDialog({
  universeId,
  sessionId,
  session,
  runActive,
  open,
  onOpenChange,
}: {
  universeId: string;
  sessionId: string;
  session: SessionView | undefined;
  runActive: boolean;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const canConfigure = useActionPermissions(universeId).can("configureSession");
  const canChooseModel = useSessionModelPermission(universeId)(session?.access);
  const integration = session?.integration;
  const controlled = session?.lifecycleControlled === true;
  const external = session?.engine === "external";
  const description = !canConfigure ? `View this session’s configuration. Operator permission is required to change it${canChooseModel && !external ? "; you can switch its model and effort from the message box." : "."}` : external
    ? "The agent this session runs, its settings, and the session’s own data."
    : controlled
      ? `Edit configuration directly. Lifecycle and chat delivery remain managed by ${controlledSessionOwnerLabel(integration)}.`
      : "Edit this live session directly, then apply the setup in one operation.";

  return (
    <SessionSettingsFrame open={open} onOpenChange={onOpenChange} external={external} description={description}>
      {external ? (
        open && <ExternalAgentSettings
          key={session.id}
          universeId={universeId}
          session={session}
          runActive={runActive}
          canConfigure={canConfigure}
        />
      ) : (
        <LiveSessionSetup
          universeId={universeId}
          sessionId={sessionId}
          session={session}
          runActive={runActive}
          enabled={open}
          onApplied={() => onOpenChange(false)}
        />
      )}
    </SessionSettingsFrame>
  );
}

function LiveSessionSetup({
  universeId,
  sessionId,
  session,
  runActive,
  enabled,
  onApplied,
}: {
  universeId: string;
  sessionId: string;
  session: SessionView | undefined;
  runActive: boolean;
  enabled: boolean;
  /** Called once the whole setup has applied; the dialog closes then. */
  onApplied: () => void;
}) {
  const canConfigure = useActionPermissions(universeId).can("configureSession");
  const queryClient = useQueryClient();
  const options = useSessionConfigEditorOptions(universeId, enabled);
  const instructions = useQuery({
    queryKey: ["session-instructions", universeId, sessionId],
    queryFn: () => api<SessionInstructionState>(
      "GET",
      `/api/ui/universes/${universeId}/sessions/${sessionId}/instructions`,
    ),
    enabled,
  });
  const environments = useQuery({ ...openEnvironmentsQuery(universeId), enabled });
  const [configDraft, setConfigDraft] = useState<SessionConfig | undefined>();
  const [originalConfig, setOriginalConfig] = useState<SessionConfig | undefined>();
  const [instructionsDraft, setInstructionsDraft] = useState<string | undefined>();
  const [originalInstructions, setOriginalInstructions] = useState<string | undefined>();
  const [activeEnvironmentDraft, setActiveEnvironmentDraft] = useState<string | null>(null);
  const [originalActiveEnvironmentId, setOriginalActiveEnvironmentId] = useState<string | null>(null);
  const data = useSessionDataDraft(universeId, sessionId, session);
  const { retentionError } = data;
  const [configError, setConfigError] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const configBase = useRef({ revision: 0, config: undefined as SessionConfig | undefined });

  useEffect(() => {
    if (!session) return;
    const config = normalizeSessionConfig(session.config);
    setConfigDraft(config);
    setOriginalConfig(config);
    configBase.current = { revision: session.configRevision, config };
    setConfigError(null);
    setError(null);
  }, [session?.configRevision]);

  useEffect(() => {
    if (!session) return;
    const environmentId = session.activeEnvironmentId ?? null;
    setActiveEnvironmentDraft(environmentId);
    setOriginalActiveEnvironmentId(environmentId);
  }, [session?.activeEnvironmentId]);

  useEffect(() => {
    if (!instructions.data) return;
    const text = instructions.data.text ?? "";
    setInstructionsDraft(text);
    setOriginalInstructions(text);
    setError(null);
  }, [instructions.data]);

  const nextWorkspaceAttachments = workspaceAttachmentsFromConfig(configDraft);
  const configDirty = !sameConfig(configDraft, originalConfig);
  const instructionsDirty = instructionsDraft !== undefined
    && originalInstructions !== undefined
    && instructionsDraft !== originalInstructions;
  const activeEnvironmentDirty = activeEnvironmentDraft !== originalActiveEnvironmentId;
  const dirty = configDirty || instructionsDirty || activeEnvironmentDirty || data.dirty;
  const pinnedProviderId = stringField(record(session?.config).model, "providerId");
  const pinnedApiKind = stringField(record(session?.config).model, "apiKind");
  const environmentError = activeEnvironmentSelectionError(
    configDraft,
    activeEnvironmentDraft,
    originalActiveEnvironmentId,
    environments.data ?? [],
  );

  const save = useMutation({
    mutationFn: async () => {
      if (!canConfigure) throw new Error("Operator permission is required to configure sessions.");
      if (!session) throw new Error("Session is still loading.");
      const attachmentError = workspaceAttachmentsError(nextWorkspaceAttachments);
      if (attachmentError) throw new Error(attachmentError);
      const desiredConfig = normalizeSessionConfig(configDraft) ?? {};
      const selectionError = activeEnvironmentSelectionError(
        desiredConfig,
        activeEnvironmentDraft,
        originalActiveEnvironmentId,
        environments.data ?? [],
      );
      if (selectionError) throw new Error(selectionError);

      const putConfig = async (config: SessionConfig) => {
        if (sameConfig(config, configBase.current.config)) return;
        const updated = await api<SessionView>(
          "PUT",
          `/api/ui/universes/${universeId}/sessions/${sessionId}/config`,
          {
            config,
            expectedConfigRevision: configBase.current.revision,
          },
        );
        configBase.current = {
          revision: updated.configRevision,
          config: normalizeSessionConfig(updated.config),
        };
      };

      await putConfig(desiredConfig);

      // After the put, which can itself activate a newly chosen default: what the
      // draft asks for here is the last word.
      if (activeEnvironmentDirty) {
        await api<SessionView>(
          "POST",
          activeEnvironmentDraft
            ? `/api/ui/universes/${universeId}/sessions/${sessionId}/environments/${encodeURIComponent(activeEnvironmentDraft)}/activate`
            : `/api/ui/universes/${universeId}/sessions/${sessionId}/environments/deactivate`,
          {},
        );
      }

      if (instructionsDirty) {
        await api<SessionView>(
          "PUT",
          `/api/ui/universes/${universeId}/sessions/${sessionId}/instructions`,
          { text: instructionsDraft?.trim() ? instructionsDraft : null },
        );
      }

      await data.write();
    },
    onSuccess: async () => {
      setError(null);
      onApplied();
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: ["session-instructions", universeId, sessionId] }),
        queryClient.invalidateQueries({ queryKey: ["environments", universeId] }),
        queryClient.invalidateQueries({ queryKey: ["session", universeId, sessionId] }),
      ]);
    },
    onError: async (err) => {
      setError(err.message);
      await queryClient.invalidateQueries({ queryKey: ["session", universeId, sessionId] });
    },
  });

  return (
    <>
      <div className="min-h-0 overflow-y-auto p-6">
        <div className="grid gap-8">
          <section className="grid gap-3">
            <div className="grid gap-0.5" {...helpTarget({
              title: "Guide this session",
              content: "Set directions just for this conversation. Review the active instruction sources below the field to see which other instructions apply.",
            })}>
              <h2 className="text-sm font-semibold">Custom instructions</h2>
              <p className="text-xs text-muted-foreground">
                Session-local instructions reconciled with the product default and workspace-linked VFS prompts.
              </p>
            </div>
            {instructions.isLoading ? (
              <p className="text-sm text-muted-foreground">Loading instructions…</p>
            ) : (
              <Textarea
                readOnly={!canConfigure}
                className="min-h-32 resize-y field-sizing-fixed p-3"
                value={instructionsDraft ?? ""}
                onChange={(event) => setInstructionsDraft(event.target.value)}
                placeholder="No custom instructions — the managed fallback applies."
                spellCheck={false}
              />
            )}
            <ActiveInstructionSources value={instructions.data} />
          </section>
          <section className="grid gap-3">
            <div className="grid gap-0.5" {...helpTarget({
              title: "Review how this session runs",
              content: "Check the model, reasoning settings and run limits here. A change to this session leaves the original profile and other conversations alone.",
            })}>
              <h2 className="text-sm font-semibold">Model configuration</h2>
              <p className="text-xs text-muted-foreground">
                Choose the model and its default reasoning behavior. Unset values inherit deployment or provider defaults.
              </p>
            </div>
            {session?.activeContext?.compaction ? (
              <div className="rounded-lg border p-3 text-xs text-muted-foreground" aria-label="Compaction status">
                <p>Compaction: {session.activeContext.compaction.effectiveMode === "disabled" ? "disabled" : session.activeContext.compaction.effectiveMode === "providerTriggered" ? "provider triggered" : "engine managed standalone"}
                  {session.activeContext.compaction.modeSource === "model" ? " · model default" : session.activeContext.compaction.modeSource === "engine" ? " · engine default" : ""}
                  {session.activeContext.compaction.pending ? " · compacting" : session.activeContext.compaction.queued ? " · queued" : ""}</p>
                <p>{session.activeContext.compaction.compactThresholdTokens != null
                  ? `Threshold: ${session.activeContext.compaction.compactThresholdTokens.toLocaleString()} tokens`
                  : session.activeContext.compaction.thresholdSource === "contextLengthError" ? "Recovers on context-length errors" : session.activeContext.compaction.thresholdSource === "providerDefault" ? "Uses the provider’s default threshold" : "Automatic compaction disabled"}
                  {` · Recovery attempts: ${session.activeContext.compaction.recoveryAttempts}`}</p>
                {session.activeContext.compaction.requestedMode !== session.activeContext.compaction.effectiveMode ? <p>Signed native context requires standalone compaction for subsequent turns.</p> : null}
              </div>
            ) : null}
            <SessionConfigEditor
              readOnly={!canConfigure}
              value={configDraft}
              onChange={(config) => {
                setConfigDraft(config);
                if (activeEnvironmentDraft && !isEnvironmentAttached(config, activeEnvironmentDraft)) setActiveEnvironmentDraft(null);
              }}
              onValidityChange={setConfigError}
              mcpServers={options.mcpServers}
              workspaces={options.workspaces}
              workspacesLoading={options.workspacesLoading}
              models={options.models}
              apiKinds={options.apiKinds}
              profiles={options.profiles}
              environments={options.environments}
              mcpToolDiscovery={options.mcpToolDiscovery}
              featureDisableReasons={resourceFeatureDisableReasons({
                config: configDraft,
              })}
              metadataSetup={(
                <MetadataEditor
                  rows={data.metadataRows}
                  onChange={data.setMetadataRows}
                  disabled={!canConfigure || save.isPending}
                />
              )}
              metadataDescription={SESSION_METADATA_DESCRIPTION}
              retentionSetup={data.canSetRetention && (
                <SessionRetentionField
                  session={session}
                  value={data.retentionDays}
                  error={retentionError}
                  disabled={!canConfigure || save.isPending}
                  onChange={data.setRetentionDays}
                />
              )}
              retentionDescription={SESSION_RETENTION_DESCRIPTION}
              environmentSetup={(
                <ActiveEnvironmentEditor
                  embedded
                  value={activeEnvironmentDraft}
                  environments={attachedEnvironments(configDraft, environments.data ?? [])}
                  loading={environments.isLoading}
                  disabled={!canConfigure || !hasSessionFeature(configDraft, "environments")}
                  onChange={setActiveEnvironmentDraft}
                />
              )}
              pinnedApiKind={pinnedApiKind || undefined}
              pinnedProviderId={pinnedProviderId || undefined}
            />
          </section>
          {environments.error && <p className="text-sm text-destructive">{environments.error.message}</p>}
          {instructions.error && <p className="text-sm text-destructive">{instructions.error.message}</p>}
        </div>
      </div>
      <div className="grid gap-2 border-t p-4">
        {canConfigure && runActive && (
          <p className="text-sm text-muted-foreground">
            Session setup can be applied after the active run finishes.
          </p>
        )}
        {environmentError && <p className="text-sm text-destructive">{environmentError}</p>}
        {retentionError && <p className="text-sm text-destructive">{retentionError}</p>}
        {error && <p className="text-sm text-destructive">{error}</p>}
        {canConfigure && <div className="flex justify-end">
          <Button
            {...helpTarget({
              title: "Apply your changes",
              content: "Finish any active run and resolve the errors shown here before applying. The button becomes available when there are changes to save.",
            })}
            disabled={
              !session
              || !dirty
              || Boolean(configError || environmentError || retentionError)
              || runActive
              || save.isPending
            }
            onClick={() => save.mutate()}
          >
            {save.isPending ? "Applying setup…" : "Apply setup"}
          </Button>
        </div>}
      </div>
    </>
  );
}

function ActiveInstructionSources({ value }: { value: SessionInstructionState | undefined }) {
  const sources = (value?.active ?? []).filter(
    (entry) => entry.key !== "instructions.050.profile",
  );
  if (!sources.length) return null;
  return (
    <div className="rounded-lg border bg-muted/30 p-3">
      <p className="text-xs font-medium">Other active instruction sources</p>
      <ul className="mt-2 grid gap-1.5 text-xs text-muted-foreground">
        {sources.map((source) => (
          <li key={`${source.key}:${source.blobRef}`} className="flex min-w-0 gap-2">
            <span className="truncate">
              {instructionSourceLabel(source.key, source.preview)}
            </span>
            {source.key && (
              <code className="ml-auto shrink-0 font-mono text-[11px]">{source.key}</code>
            )}
          </li>
        ))}
      </ul>
    </div>
  );
}

function instructionSourceLabel(key: string | null, preview: string | null): string {
  if (key === "instructions.000.default") return "Product default";
  if (key?.startsWith("instructions.100.prompts")) return preview ?? "Workspace-linked VFS prompt";
  return preview ?? key ?? "Managed instructions";
}

const ACTIVE_ENVIRONMENT_HELP = "The one universe environment used by process and environment-targeted tools. Selection does not transfer ownership. Saving a new default environment activates it when nothing else stays active.";

function ActiveEnvironmentEditor({
  value,
  environments: allEnvironments,
  loading,
  disabled,
  embedded = false,
  onChange,
}: {
  value: string | null;
  environments: Environment[];
  loading: boolean;
  disabled: boolean;
  embedded?: boolean;
  onChange: (environmentId: string | null) => void;
}) {
  const none = "__no_active_environment__";
  const environments = selectableEnvironments(allEnvironments, value);
  const ids = [...new Set([
    ...environments.map((environment) => environment.environmentId),
    ...(value ? [value] : []),
  ])];
  const content = (
    <>
      {disabled && (
        <p className="rounded-lg border border-dashed p-3 text-sm text-muted-foreground">
          Enable the Environments feature to select an active environment.
        </p>
      )}
      <Select
        value={value ?? none}
        disabled={disabled || loading}
        onValueChange={(environmentId) => onChange(environmentId === none ? null : environmentId as string)}
      >
        <SelectTrigger className="w-full">
          <SelectValue>
            {(environmentId: string) => {
              if (environmentId === none) return "No active environment";
              const environment = environments.find((candidate) => candidate.environmentId === environmentId);
              return environment ? environmentLabel(environment) : `${environmentId} (unavailable)`;
            }}
          </SelectValue>
        </SelectTrigger>
        <SelectContent>
          <SelectItem value={none}>No active environment</SelectItem>
          {ids.map((environmentId) => {
            const environment = environments.find((candidate) => candidate.environmentId === environmentId);
            return (
              <SelectItem
                key={environmentId}
                value={environmentId}
                disabled={!environment
                  || (!isActivatableEnvironmentStatus(environment.status) && environmentId !== value)}
              >
                {environment
                  ? `${environmentLabel(environment)}${environment.status === "ready" ? "" : ` — ${environment.status}`}`
                  : `${environmentId} (unavailable)`}
              </SelectItem>
            );
          })}
        </SelectContent>
      </Select>
    </>
  );

  if (embedded) {
    return (
      <div className="grid gap-3">
        <div className="grid gap-0.5">
          <p className="text-sm font-medium">Active environment</p>
          <p className="text-xs text-muted-foreground">
            {ACTIVE_ENVIRONMENT_HELP}
          </p>
        </div>
        {content}
      </div>
    );
  }

  return (
    <SetupEditorSection
      title="Active environment"
      description={ACTIVE_ENVIRONMENT_HELP}
    >
      {content}
    </SetupEditorSection>
  );
}

function activeEnvironmentSelectionError(
  config: SessionConfig | undefined,
  environmentId: string | null,
  originalEnvironmentId: string | null,
  environments: Environment[],
): string | null {
  if (!environmentId) return null;
  if (!hasSessionFeature(config, "environments")) {
    return "An active environment requires the Environments feature.";
  }
  if (!isEnvironmentAttached(config, environmentId)) return `Attach environment ${environmentId} before activating it.`;
  const environment = environments.find((candidate) => candidate.environmentId === environmentId);
  if (!environment) {
    return environmentId === originalEnvironmentId
      ? null
      : `Environment is unavailable: ${environmentId}`;
  }
  if (environmentId !== originalEnvironmentId && !isActivatableEnvironmentStatus(environment.status)) {
    return `Environment is not currently selectable: ${environmentId} (${environment.status})`;
  }
  return null;
}

function environmentLabel(environment: Environment): string {
  return `${environmentName(environment)} (${environment.environmentId})`;
}

function sameConfig(left: SessionConfig | undefined, right: SessionConfig | undefined): boolean {
  return JSON.stringify(normalizeSessionConfig(left) ?? {})
    === JSON.stringify(normalizeSessionConfig(right) ?? {});
}

function record(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value)
    ? value as Record<string, unknown>
    : {};
}

function stringField(value: unknown, key: string): string {
  const field = record(value)[key];
  return typeof field === "string" ? field : "";
}
