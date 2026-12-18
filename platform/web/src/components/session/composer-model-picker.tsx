import { useState } from "react";
import { ComposerModelMenu } from "./composer-model-menu";
import {
  effortLabel,
  effortShortLabel,
  type ComposerModelChoice,
  type RunChoice,
} from "@/lib/composer-model";
import { Button } from "@/components/ui/button";

/// The model pill: the model and reasoning effort the next message runs
/// with. Choices override the session for each message sent from here and
/// never change the stored configuration unless saved as its default.
export function ModelPicker({ choice, stored, runActive, newSession, canSaveDefault, onChange, onSaveDefault }: {
  choice: ComposerModelChoice;
  stored: RunChoice;
  runActive: boolean;
  newSession?: boolean;
  canSaveDefault: boolean;
  onChange: (next: RunChoice) => void;
  onSaveDefault: () => Promise<void>;
}) {
  const [open, setOpen] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string>();
  const overridden = choice.options !== undefined;
  const effortOptions = [
    ...(choice.session.reasoningEffort ? [] : [undefined]),
    ...choice.efforts,
  ];
  const pick = (patch: RunChoice) => {
    setSaveError(undefined);
    onChange({ ...stored, ...patch });
  };
  const save = async () => {
    setSaving(true);
    setSaveError(undefined);
    try {
      await onSaveDefault();
    } catch (cause) {
      setSaveError(cause instanceof Error ? cause.message : "Could not save the session default.");
    } finally {
      setSaving(false);
    }
  };
  // Nothing chosen and nothing in the session: the model's catalog default
  // applies when it has one, else the provider's.
  const modelEffort = choice.modelDefaults.reasoningEffort ?? undefined;
  const defaultEffortLabel = modelEffort ? `Model default · ${effortLabel(modelEffort)}` : "Provider default";
  const shownEffort = choice.reasoningEffort ?? modelEffort;
  const summary = `${choice.modelLabel}, ${effortLabel(shownEffort).toLowerCase()} effort`;

  return (
    <ComposerModelMenu open={open} onOpenChange={setOpen} label={choice.modelLabel}
      ariaLabel={`Model: ${summary}${overridden ? " (differs from the session)" : ""}. Change model or effort`}
      effortLabel={effortShortLabel(shownEffort)} overridden={overridden}
      searchPlaceholder={`Search ${choice.route.providerId} models`} onCustomModel={(model) => pick({ model })}
      models={choice.models.map(({ model, displayName, description }) => ({
        value: model, label: displayName, description, selected: model === choice.model, sessionDefault: model === choice.session.model,
        onSelect: () => pick({ model }),
      }))}
      efforts={effortOptions.map((effort) => ({
        value: effort ?? "", label: effort ? effortLabel(effort) : defaultEffortLabel,
        selected: effort === choice.reasoningEffort, sessionDefault: Boolean(effort && effort === choice.session.reasoningEffort),
        onSelect: () => pick({ reasoningEffort: effort }),
      }))}
      footer={<>
        <p className="min-w-0 flex-1" role={saveError ? "alert" : undefined}>
          {saveError
            ? <span className="text-destructive">{saveError}</span>
            : overridden
              ? newSession ? "Applies to messages you send in this session." : "Applies to each message you send from here. Steering joins the running run as it is."
              : "Matches the session configuration."}
        </p>
        {overridden && (
          <Button type="button" variant="ghost" size="xs" onClick={() => { setSaveError(undefined); onChange({}); }}>Reset</Button>
        )}
        {canSaveDefault && (
          <Button type="button" variant="outline" size="xs" disabled={!overridden || runActive || saving}
            title={runActive ? "The session configuration can change once no run is active." : undefined}
            onClick={() => void save()}>
            {saving ? "Saving…" : "Save as session default"}
          </Button>
        )}
      </>} />
  );
}
