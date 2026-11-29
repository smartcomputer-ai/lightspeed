import { useId } from "react";
import type { SessionConfigOption } from "@lightspeed-ai/sdk";
import type { SessionView } from "@/api";
import { externalAgentSettingsIdle, selectChoice, useExternalAgentSettings, valueLabel } from "@/lib/sessions/external-agent-settings";
import { Button } from "@/components/ui/button";
import { Select, SelectContent, SelectGroup, SelectItem, SelectLabel, SelectTrigger, SelectValue } from "@/components/ui/select";
import { SettingsDisclosure } from "@/components/ui/settings-disclosure";
import { Switch } from "@/components/ui/switch";
import { SetupEditorSection } from "./setup-editor-section";

export function ExternalAgentSettings({ universeId, session, runActive, canConfigure }: {
  universeId: string;
  session: SessionView;
  runActive: boolean;
  canConfigure: boolean;
}) {
  const idle = externalAgentSettingsIdle(session, runActive);
  const overrides = session.config?.type === "external" ? session.config.options : undefined;
  const entries = overrides && typeof overrides === "object" ? Object.entries(overrides) : [];

  return (
    <div className="min-h-0 overflow-y-auto p-6">
      <SetupEditorSection title="Agent">
        <div className="grid gap-1.5">
          <h3 className="text-xs font-medium text-muted-foreground">Saved overrides</h3>
          {entries.length ? (
            <dl className="divide-y rounded-lg border px-3">
              {entries.map(([id, value]) => <div key={id} className="flex items-baseline justify-between gap-4 py-2">
                <dt className="min-w-0 wrap-anywhere font-mono text-xs">{id}</dt>
                <dd className="min-w-0 wrap-anywhere text-right text-sm">{String(value)}</dd>
              </div>)}
            </dl>
          ) : <p className="text-sm text-muted-foreground">Using the agent’s own settings.</p>}
        </div>
        {canConfigure && idle && (
          <SettingsDisclosure action="Configure agent" label="Agent settings" summary="Loading live options may start the agent.">
            <AgentOptions universeId={universeId} sessionId={session.id} />
          </SettingsDisclosure>
        )}
        {canConfigure && !idle && <p className="text-xs text-muted-foreground">
          {session.lifecycleStatus === "closed" ? "This session is closed."
            : session.executionFailure ? "This session must be running to change agent settings."
              : "Agent settings can be changed while the session is idle."}
        </p>}
      </SetupEditorSection>
    </div>
  );
}

function AgentOptions({ universeId, sessionId }: { universeId: string; sessionId: string }) {
  const { snapshot, desired, discovery, saving, busy, saveError, save, change } = useExternalAgentSettings(universeId, sessionId, true);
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
