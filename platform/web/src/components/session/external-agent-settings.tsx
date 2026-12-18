import { helpTarget } from "@/components/ui/help-target";
import { useEffect, useId, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { SessionConfigOption } from "@lightspeed-ai/sdk";
import type { SessionView } from "@/api";
import { MetadataIcon, RetentionIcon } from "@/icons";
import { environmentName, openEnvironmentsQuery } from "@/lib/environments";
import { externalAgentSettingsIdle, selectChoice, useExternalAgentSettings, valueLabel } from "@/lib/sessions/external-agent-settings";
import { Button } from "@/components/ui/button";
import { Select, SelectContent, SelectGroup, SelectItem, SelectLabel, SelectTrigger, SelectValue } from "@/components/ui/select";
import { SettingsDisclosure } from "@/components/ui/settings-disclosure";
import { Switch } from "@/components/ui/switch";
import { MetadataEditor } from "./metadata-editor";
import { ExpandableSetupPanel } from "./session-config-editor";
import {
  SESSION_METADATA_DESCRIPTION,
  SESSION_RETENTION_DESCRIPTION,
  SessionRetentionField,
  useSessionDataDraft,
} from "./session-data-settings";
import { externalAgentIdentity } from "./session-meta";
import { SetupEditorSection } from "./setup-editor-section";

type AgentSettings = ReturnType<typeof useExternalAgentSettings>;

export function ExternalAgentSettings({ universeId, session, runActive, canConfigure }: {
  universeId: string;
  session: SessionView;
  runActive: boolean;
  canConfigure: boolean;
}) {
  return (
    <div className="min-h-0 overflow-y-auto p-6">
      <div className="grid gap-8">
        <AgentSection universeId={universeId} session={session} runActive={runActive} canConfigure={canConfigure} />
        <SessionDataSection universeId={universeId} session={session} canConfigure={canConfigure} />
      </div>
    </div>
  );
}

function AgentSection({ universeId, session, runActive, canConfigure }: {
  universeId: string;
  session: SessionView;
  runActive: boolean;
  canConfigure: boolean;
}) {
  const idle = externalAgentSettingsIdle(session, runActive);
  // Discovery can start the agent, so it waits for the disclosure and never
  // resumes on its own once a run has closed it.
  const [open, setOpen] = useState(false);
  useEffect(() => {
    if (!idle) setOpen(false);
  }, [idle]);
  const live = canConfigure && idle && open;
  const settings = useExternalAgentSettings(universeId, session.id, live);
  const overrides = session.config?.type === "external" ? session.config.options : undefined;
  const entries = overrides && typeof overrides === "object" ? Object.entries(overrides) : [];
  // The live controls say which values are overrides, by name. The stored
  // list is the offline view of the same map.
  const liveOptionsShown = live && Boolean(settings.snapshot) && !settings.discovery.isError;

  return (
    <SetupEditorSection title="Agent" description="The agent, environment, and working directory were chosen when the session was created.">
      <LaunchFacts universeId={universeId} session={session} />
      {!liveOptionsShown && (
        <div className="grid gap-1.5">
          <h3 className="text-xs font-medium text-muted-foreground">Saved overrides</h3>
          {entries.length ? (
            <dl aria-label="Saved overrides" className="divide-y rounded-lg border px-3">
              {entries.map(([id, value]) => <div key={id} className="flex items-baseline justify-between gap-4 py-2">
                <dt className="min-w-0 wrap-anywhere font-mono text-xs">{id}</dt>
                <dd className="min-w-0 wrap-anywhere text-right text-sm">{String(value)}</dd>
              </div>)}
            </dl>
          ) : <p className="text-sm text-muted-foreground">Using the agent’s own settings.</p>}
        </div>
      )}
      {canConfigure && idle && (
        <SettingsDisclosure open={open} onOpenChange={setOpen} action="Configure agent" label="Agent settings"
          summary="Loading live options may start the agent.">
          <AgentOptions settings={settings} />
        </SettingsDisclosure>
      )}
      {canConfigure && !idle && <p className="text-xs text-muted-foreground">
        {session.lifecycleStatus === "closed" ? "This session is closed."
          : session.executionFailure ? "This session must be running to change agent settings."
            : "Agent settings can be changed while the session is idle."}
      </p>}
    </SetupEditorSection>
  );
}

/// What the session was launched with. None of it can change afterwards.
function LaunchFacts({ universeId, session }: { universeId: string; session: SessionView }) {
  const agent = externalAgentIdentity(session);
  const environmentId = session.activeEnvironmentId ?? undefined;
  const environments = useQuery({ ...openEnvironmentsQuery(universeId), enabled: Boolean(environmentId) });
  const environment = environments.data?.find((item) => item.environmentId === environmentId);
  const environmentLabel = environment ? environmentName(environment) : environmentId;
  const id = (value: string | undefined, shown: string | undefined) => value && value !== shown
    ? <span className="ml-2 font-mono text-xs text-muted-foreground">{value}</span> : null;
  const row = "flex items-baseline justify-between gap-4 py-2";
  const term = "shrink-0 text-xs text-muted-foreground";
  const detail = "min-w-0 wrap-anywhere text-right text-sm";
  return (
    <dl aria-label="Launch" className="divide-y rounded-lg border px-3" {...helpTarget({
      title: "Check where the agent runs",
      content: "The launch settings come from session creation. Agent options can change while the session is idle. Loading live options may start the agent.",
    })}>
      <div className={row}>
        <dt className={term}>Agent</dt>
        <dd className={detail}>
          <agent.icon className="mr-1.5 inline size-4 align-text-bottom" aria-hidden="true" />
          {agent.name}{id(agent.id, agent.name)}
        </dd>
      </div>
      <div className={row}>
        <dt className={term}>Environment</dt>
        <dd className={detail}>{environmentLabel ?? "Unknown"}{id(environmentId, environmentLabel)}</dd>
      </div>
      <div className={row}>
        <dt className={term}>Working directory</dt>
        <dd className={detail}>
          {session.externalCwd ? <span className="font-mono text-xs">{session.externalCwd}</span> : "Environment default"}
        </dd>
      </div>
    </dl>
  );
}

function AgentOptions({ settings }: { settings: AgentSettings }) {
  const { snapshot, desired, discovery, saving, busy, saveError, save, change } = settings;
  const savedIds = Object.keys(desired);
  const options = snapshot?.options ?? [];
  const missing = savedIds.filter((id) => !options.some((option) => option.id === id));

  return (
    <>
      {saving && <p role="status" className="text-xs text-muted-foreground">Saving settings…</p>}
      {saveError && <p role="alert" className="text-xs text-destructive">{saveError}</p>}
      {discovery.isError ? (
        <div className="grid justify-items-start gap-2">
          <p role="alert" className="text-sm text-destructive">{discovery.error.message}</p>
          <Button type="button" variant="outline" size="sm" disabled={busy} onClick={() => void discovery.refetch()}>Retry</Button>
        </div>
      ) : snapshot ? (
        <>
          {snapshot.requiresConfirmation && (
            <div className="grid justify-items-start gap-2">
              <p role="status" className="text-sm">The agent may have applied part of the last change. Confirm its settings before starting another run.</p>
              <Button type="button" variant="outline" size="sm" disabled={busy} onClick={() => save(desired)}>
                {savedIds.length ? "Reapply saved overrides" : "Use current agent settings"}
              </Button>
            </div>
          )}
          {(options.length > 0 || missing.length > 0) && (
            <p className="text-xs text-muted-foreground">Each change is saved immediately and applies to later runs in this session.</p>
          )}
          {options.map((option) => <OptionField key={option.id} option={option}
            saved={Object.hasOwn(desired, option.id) ? desired[option.id] : undefined}
            disabled={busy} onChange={(value) => change(option.id, value)} />)}
          {missing.map((id) => (
            <div key={id} className="grid gap-1 text-sm">
              <span className="wrap-anywhere">{id}</span>
              <span className="text-xs text-muted-foreground">Saved as {String(desired[id])}. The agent no longer offers this option.</span>
              <OverrideAction action="Remove override" name={id} disabled={busy} onClick={() => change(id)} />
            </div>
          ))}
          {!options.length && !missing.length && !snapshot.requiresConfirmation && <p className="text-sm text-muted-foreground">This agent has no configurable settings.</p>}
          {savedIds.length > 1 && (
            <Button type="button" variant="outline" size="sm" className="w-fit" disabled={busy} onClick={() => save({})}>
              Remove all overrides
            </Button>
          )}
        </>
      ) : <p role="status" className="text-sm text-muted-foreground">Loading agent settings…</p>}
    </>
  );
}

/// Metadata and retention live beside the session, so they are edited as a
/// draft and saved together, apart from the agent's own settings.
function SessionDataSection({ universeId, session, canConfigure }: {
  universeId: string;
  session: SessionView;
  canConfigure: boolean;
}) {
  const client = useQueryClient();
  const data = useSessionDataDraft(universeId, session.id, session);
  const save = useMutation({
    mutationFn: () => data.write(),
    onSettled: () => client.invalidateQueries({ queryKey: ["session", universeId, session.id] }),
  });
  const disabled = !canConfigure || save.isPending;

  return (
    <SetupEditorSection title="Session data" description="Organize sessions with metadata and control how long retained data is kept.">
      <div className="grid min-w-0 gap-2" {...helpTarget({
        title: "Organize this session",
        content: "Use metadata to find related sessions with the filters in the session list. Session data is saved separately from agent options.",
      })}>
        <ExpandableSetupPanel title="Session metadata" description={SESSION_METADATA_DESCRIPTION} icon={MetadataIcon}>
          <MetadataEditor rows={data.metadataRows} onChange={data.setMetadataRows} disabled={disabled} />
        </ExpandableSetupPanel>
        {data.canSetRetention && (
          <ExpandableSetupPanel title="Automatic deletion" description={SESSION_RETENTION_DESCRIPTION} icon={RetentionIcon}>
            <SessionRetentionField session={session} value={data.retentionDays} error={data.retentionError}
              disabled={disabled} onChange={data.setRetentionDays} />
          </ExpandableSetupPanel>
        )}
      </div>
      {save.error && <p role="alert" className="text-sm text-destructive">{save.error.message}</p>}
      {canConfigure && (
        <div className="flex items-center justify-end gap-3">
          {save.isSuccess && !data.dirty && <p role="status" className="text-xs text-muted-foreground">Saved.</p>}
          <Button type="button" size="sm" disabled={!data.dirty || Boolean(data.retentionError) || save.isPending}
            onClick={() => save.mutate()}>
            {save.isPending ? "Saving…" : "Save session data"}
          </Button>
        </div>
      )}
    </SetupEditorSection>
  );
}

function OptionField({ option, saved, disabled, onChange }: {
  option: SessionConfigOption; saved?: string | boolean; disabled: boolean; onChange: (value?: string | boolean) => void;
}) {
  const id = useId();
  const descriptionId = option.description ? id + "-description" : undefined;
  const canKeep = saved !== option.currentValue && (option.type === "boolean" || selectChoice(option, option.currentValue) !== undefined);
  return (
    <div className="grid min-w-0 gap-1.5">
      <div className="flex items-center justify-between gap-2">
        <label htmlFor={id} className="text-sm font-medium">{option.name}</label>
        {option.type === "boolean" && <Switch id={id} aria-describedby={descriptionId} disabled={disabled}
          checked={option.currentValue} onCheckedChange={onChange} />}
      </div>
      {option.description && <p id={descriptionId} className="text-xs text-muted-foreground">{option.description}</p>}
      {option.type === "select" && (
        <Select value={option.currentValue} disabled={disabled}
          onValueChange={(value: string | null) => { if (value !== null && value !== option.currentValue) onChange(value); }}>
          <SelectTrigger id={id} size="sm" aria-describedby={descriptionId}>
            <SelectValue>{valueLabel(option, option.currentValue)}</SelectValue>
          </SelectTrigger>
          <SelectContent>
            {option.options.map((item) => "group" in item ? (
              <SelectGroup key={item.group}>
                <SelectLabel>{item.name}</SelectLabel>
                {item.options.map((choice) => <SelectItem key={choice.value} value={choice.value} title={choice.description ?? undefined}>{choice.name}</SelectItem>)}
              </SelectGroup>
            ) : <SelectItem key={item.value} value={item.value} title={item.description ?? undefined}>{item.name}</SelectItem>)}
          </SelectContent>
        </Select>
      )}
      {saved !== undefined && saved !== option.currentValue && (
        <p className="text-xs text-muted-foreground">
          Saved override is {valueLabel(option, saved)}.
        </p>
      )}
      {(canKeep || saved !== undefined) && (
        <div className="flex flex-wrap gap-x-3 gap-y-1">
          {canKeep && <OverrideAction action="Keep this value" name={option.name} disabled={disabled} onClick={() => onChange(option.currentValue)} />}
          {saved !== undefined && <OverrideAction action="Remove override" name={option.name} disabled={disabled} onClick={() => onChange()} />}
        </div>
      )}
    </div>
  );
}

function OverrideAction({ action, name, disabled, onClick }: { action: "Remove override" | "Keep this value"; name: string; disabled: boolean; onClick: () => void }) {
  return <button type="button" disabled={disabled} onClick={onClick} aria-label={`${action} for ${name}`}
    className="w-fit cursor-action text-xs text-muted-foreground underline underline-offset-4 disabled:opacity-50">{action}</button>;
}
