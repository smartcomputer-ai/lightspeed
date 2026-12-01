import { useEffect, useRef, useState } from "react";
import type { SessionConfigChoice, SessionConfigOption } from "@lightspeed-ai/sdk";
import { useExternalAgentSettings, valueLabel } from "@/lib/sessions/external-agent-settings";
import { Button } from "@/components/ui/button";
import { ComposerModelMenu, type ModelMenuOption } from "./composer-model-menu";

export function ExternalComposerModelPicker({ universeId, sessionId, idle, onOpenSettings }: {
  universeId: string; sessionId: string; idle: boolean; onOpenSettings: () => void;
}) {
  const [open, setOpen] = useState(false);
  const openingSettings = useRef(false);
  const { discovery, snapshot, busy, saving, saveError, resetSaveError, change } = useExternalAgentSettings(universeId, sessionId, open && idle);
  useEffect(() => {
    if (!idle) setOpen(false);
  }, [idle]);
  const model = snapshot?.options.find((option) => option.category === "model" && option.type === "select");
  const effort = snapshot?.options.find((option) => option.category === "thought_level");
  const modelLabel = model && valueLabel(model, model.currentValue);
  const effortLabel = effort && valueLabel(effort, effort.currentValue);

  let notice;
  if (discovery.isError) notice = <div className="grid justify-items-start gap-2 px-3 py-2">
    <p role="alert" className="text-xs text-destructive">{discovery.error.message}</p>
    <Button type="button" variant="outline" size="xs" disabled={busy} onClick={() => void discovery.refetch()}>Retry</Button>
  </div>;
  else if (!snapshot) notice = <p role="status" className="px-3 py-2 text-sm text-muted-foreground">Loading agent settings…</p>;
  else if (snapshot.requiresConfirmation) notice = <p role="status" className="px-3 py-2 text-sm">Confirm the agent’s current configuration in Session settings before starting a run.</p>;
  else if (!model && !effort) notice = <p className="px-3 py-2 text-sm text-muted-foreground">This agent offers no model or reasoning choices.</p>;

  return <ComposerModelMenu open={open && idle} onOpenChange={(next) => {
    if (next) {
      openingSettings.current = false;
      resetSaveError();
    }
    setOpen(next);
  }}
    disabled={!idle} label={modelLabel ?? effortLabel ?? "Model"} effortLabel={modelLabel ? effortLabel : undefined}
    ariaLabel={`Model${modelLabel ? `: ${modelLabel}` : ""}${effortLabel ? `, ${effortLabel} effort` : ""}. Change model or effort`}
    models={model && !discovery.isError ? menuOptions(model, change) : undefined}
    efforts={effort && !discovery.isError ? menuOptions(effort, change) : undefined}
    saving={busy || !idle || snapshot?.requiresConfirmation} notice={notice} finalFocus={() => !openingSettings.current}
    footer={<>
      <div className="min-w-0 flex-1">
        <p>Applies to this session.</p>
        {saving && <p role="status">Saving settings…</p>}
        {saveError && <p role="alert" className="text-destructive">{saveError}</p>}
      </div>
      <Button type="button" variant="outline" size="xs" onClick={() => {
        openingSettings.current = true;
        setOpen(false);
        onOpenSettings();
      }}>Session settings…</Button>
    </>} />;
}

function menuOptions(option: SessionConfigOption, change: (id: string, value: string | boolean) => void): ModelMenuOption[] {
  if (option.type === "boolean") return [true, false].map((value) => ({
    value: String(value), label: valueLabel(option, value), selected: option.currentValue === value,
    onSelect: () => change(option.id, value),
  }));
  function row(choice: SessionConfigChoice, group?: ModelMenuOption["group"]): ModelMenuOption {
    return {
      value: choice.value, label: choice.name, description: choice.description,
      selected: option.currentValue === choice.value, group, onSelect: () => change(option.id, choice.value),
    };
  }
  return option.options.flatMap((entry) => "group" in entry
    ? entry.options.map((choice) => row(choice, { id: entry.group, name: entry.name }))
    : [row(entry)]);
}
