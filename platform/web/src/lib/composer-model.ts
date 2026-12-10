import type { MessageRunOptions } from "@lightspeed-ai/platform-shared";
import type { ModelApiKindView, ModelConfig, ModelInputType, ModelOption, ModelSettingDefaultsView } from "@/api";
import { modelFromConfig } from "@/lib/model-defaults";
import { modelSummary } from "@/lib/model-summary";

/// What the composer's model pill has chosen for the messages it sends.
/// Each field is an override of the session configuration; an absent field
/// follows the session. Other generation settings, such as the processing
/// tier, are edited in the session configuration only.
export interface RunChoice {
  model?: string;
  reasoningEffort?: string;
}

export interface ComposerModelChoice {
  /// The session's pinned route; only the model name may change per run.
  route: ModelConfig;
  model: string;
  modelLabel: string;
  reasoningEffort?: string;
  session: { model: string; reasoningEffort?: string };
  /// Models on the session's provider and API, the session model first.
  /// `description` is a short summary of the model's limit and price.
  models: Array<{ model: string; displayName: string; description?: string }>;
  /// The chosen model's efforts, else its API kind's vocabulary.
  efforts: readonly string[];
  /// Input types the chosen model reads; undefined when unknown.
  inputTypes?: readonly ModelInputType[];
  /// Values the chosen model's catalog entry gives for unset settings.
  modelDefaults: ModelSettingDefaultsView;
  /// The overrides to send with a message; undefined when the choice
  /// matches the session configuration.
  options?: MessageRunOptions;
}

function record(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" ? value as Record<string, unknown> : {};
}

/// The effort values to offer for a model: its own when known, else what its
/// API kind's adapter can send, else none.
export function modelEfforts(
  option: Pick<ModelOption, "capabilities"> | undefined,
  apiKind: string,
  apiKinds: readonly ModelApiKindView[] | undefined,
): readonly string[] {
  const own = option?.capabilities.reasoningEfforts;
  if (own?.length) return own;
  return apiKinds?.find((kind) => kind.apiKind === apiKind)?.reasoningEfforts ?? [];
}

/// Resolves the pill's state from the session config, discovered models, and
/// the stored choice. Returns null when the session has no model route.
export function composerModelChoice(
  config: unknown,
  discovered: readonly ModelOption[] | undefined,
  choice: RunChoice,
  apiKinds?: readonly ModelApiKindView[],
): ComposerModelChoice | null {
  const route = modelFromConfig(config);
  if (!route) return null;
  const generation = record(record(config).generation);
  const session = {
    model: route.model,
    ...(typeof generation.reasoningEffort === "string" && generation.reasoningEffort ? { reasoningEffort: generation.reasoningEffort } : {}),
  };
  const sameRoute = (discovered ?? []).filter((option) => option.providerId === route.providerId && option.apiKind === route.apiKind);
  const model = choice.model ?? session.model;
  const models = new Map<string, { displayName: string; description?: string }>();
  const entry = (option: ModelOption) => {
    const description = modelSummary(option);
    return { displayName: option.displayName || option.model, ...(description ? { description } : {}) };
  };
  const sessionOption = sameRoute.find((option) => option.model === session.model);
  models.set(session.model, sessionOption ? entry(sessionOption) : { displayName: session.model });
  for (const option of sameRoute) if (!models.has(option.model)) models.set(option.model, entry(option));
  if (!models.has(model)) models.set(model, { displayName: model });
  const chosen = sameRoute.find((option) => option.model === model);
  const reasoningEffort = choice.reasoningEffort ?? session.reasoningEffort;
  const options: MessageRunOptions = {
    ...(model !== session.model ? { model: { ...route, model } } : {}),
    ...(reasoningEffort && reasoningEffort !== session.reasoningEffort ? { reasoningEffort } : {}),
  };
  return {
    route,
    model,
    modelLabel: models.get(model)?.displayName ?? model,
    ...(reasoningEffort ? { reasoningEffort } : {}),
    session,
    models: [...models].map(([name, item]) => ({ model: name, ...item })),
    efforts: modelEfforts(chosen, route.apiKind, apiKinds),
    ...(chosen?.inputTypes ? { inputTypes: chosen.inputTypes } : {}),
    modelDefaults: chosen?.defaults ?? {},
    ...(Object.keys(options).length ? { options } : {}),
  };
}

/// Drops fields that equal the session's value, so a choice that returns to
/// the session setting stops overriding it.
export function normalizeRunChoice(choice: RunChoice, session: ComposerModelChoice["session"]): RunChoice {
  return {
    ...(choice.model && choice.model !== session.model ? { model: choice.model } : {}),
    ...(choice.reasoningEffort && choice.reasoningEffort !== session.reasoningEffort ? { reasoningEffort: choice.reasoningEffort } : {}),
  };
}

const EFFORT_LABELS: Readonly<Record<string, string>> = {
  none: "None", minimal: "Minimal", low: "Low", medium: "Medium", high: "High", xhigh: "Extra high", max: "Max",
};
export function effortLabel(effort: string | undefined): string {
  if (!effort) return "Default";
  return EFFORT_LABELS[effort] ?? effort.charAt(0).toUpperCase() + effort.slice(1);
}
/// The pill's compact effort word.
export function effortShortLabel(effort: string | undefined): string {
  return effort === "xhigh" ? "XHigh" : effortLabel(effort);
}

/// The session config after saving the choice as its default: the model
/// name and reasoning effort change, everything else stays as stored.
export function configWithRunChoice(config: Record<string, unknown>, choice: ComposerModelChoice): Record<string, unknown> {
  const generation = { ...record(config.generation) };
  if (choice.reasoningEffort) generation.reasoningEffort = choice.reasoningEffort;
  return {
    ...config,
    model: { ...choice.route, model: choice.model },
    ...(Object.keys(generation).length ? { generation } : {}),
  };
}
