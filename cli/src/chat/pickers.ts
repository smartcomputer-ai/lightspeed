import type { InteractionView, ModelConfig, ModelListResponse, ModelView, SessionSummaryView, SkillCatalogView } from "@lightspeed-ai/sdk";
import { skillChoices, skillSource } from "./skills.js";
import { ago, count, oneLine } from "./ui/text.js";

/** One row of a picker. A row with `disabled` is shown with the reason and cannot be chosen. */
export interface Choice<T> {
  value: T;
  label: string;
  description?: string;
  current?: boolean;
  disabled?: string;
}

const TOKEN_CHOICES = [1024, 2048, 4096, 8192, 16384];

/** The models a session can switch to: its provider and API kind are fixed. */
export function modelChoices({ models = [] }: ModelListResponse, current: ModelConfig): Choice<string>[] {
  const choices = models.filter(model => model.providerId === current.providerId && model.apiKind === current.apiKind)
    .map(model => ({ value: model.model, label: model.model, description: modelFacts(model), current: model.model === current.model }));
  return choices.some(choice => choice.current) ? choices : [{ value: current.model, label: current.model, description: "not listed by the provider", current: true }, ...choices];
}

function modelFacts({ displayName, model, capabilities, defaults }: ModelView): string {
  const { reasoningEfforts, maxInputTokens } = capabilities;
  return [
    displayName === model ? "" : displayName,
    maxInputTokens ? `${count(maxInputTokens)} input` : "",
    reasoningEfforts?.length ? `effort ${reasoningEfforts.join("/")}${defaults?.reasoningEffort ? ` (${defaults.reasoningEffort})` : ""}` : "",
  ].filter(Boolean).join(" · ");
}

function find(list: ModelListResponse, current: ModelConfig | undefined): ModelView | undefined {
  return current && list.models?.find(model => model.providerId === current.providerId && model.apiKind === current.apiKind && model.model === current.model);
}

/** The model's own efforts, or those of its API kind while they are unknown. */
export function effortChoices(list: ModelListResponse, model: ModelConfig | undefined, current: string | undefined): Choice<string | undefined>[] {
  const known = find(list, model);
  const efforts = new Set(known?.capabilities.reasoningEfforts ?? list.apiKinds?.find(kind => kind.apiKind === model?.apiKind)?.reasoningEfforts ?? []);
  if (current) efforts.add(current);
  const standard = known?.defaults?.reasoningEffort;
  return [undefined, ...efforts].map(effort => ({
    value: effort, label: effort ?? "default", current: effort === current,
    ...(effort === undefined ? { description: standard ? `the model's default: ${standard}` : "left to the session or model" } : {}),
  }));
}

export function tokenChoices(list: ModelListResponse, model: ModelConfig | undefined, current: number | undefined): Choice<number | undefined>[] {
  const known = find(list, model);
  const limit = known?.capabilities.maxOutputTokens ?? undefined;
  const values = new Set(TOKEN_CHOICES.filter(tokens => limit === undefined || tokens < limit));
  if (limit !== undefined) values.add(limit);
  if (current !== undefined) values.add(current);
  const standard = known?.defaults?.maxOutputTokens;
  return [undefined, ...[...values].sort((a, b) => a - b)].map(tokens => ({
    value: tokens, label: tokens === undefined ? "default" : String(tokens), current: tokens === current,
    ...(tokens === undefined ? { description: standard ? `the model's default: ${standard}` : "left to the session or model" }
      : tokens === limit ? { description: "the model's limit" } : {}),
  }));
}

export function sessionChoices(sessions: readonly SessionSummaryView[], currentId: string, now = Date.now()): Choice<string>[] {
  return sessions.map(session => ({
    value: session.id,
    label: oneLine(session.displayName || session.lastMessagePreview || session.id).slice(0, 60) || session.id,
    description: [ago(now - session.updatedAtMs), session.activity === "idle" ? "" : session.activity, session.lifecycleStatus === "closed" ? "closed" : "", session.id].filter(Boolean).join(" · "),
    current: session.id === currentId,
  }));
}

export function skillPickerChoices(catalogs: readonly SkillCatalogView[]): Choice<string>[] {
  return skillChoices(catalogs).map(({ catalog, skill, unusable }) => ({
    value: skill.skillId, label: skill.name,
    description: `${skillSource(catalog)} · ${oneLine(skill.shortDescription ?? skill.description)}`,
    ...(unusable ? { disabled: unusable } : {}),
  }));
}

export type Response = { action: "accept"; answer?: string } | { action: "decline" } | { action: "write" };

/** Ways to respond to an open interaction. "write" asks for the answer as text. */
export function responseChoices(interaction: InteractionView): Choice<Response>[] {
  if (interaction.kind === "approval") {
    return [{ value: { action: "accept" }, label: "Approve" }, { value: { action: "decline" }, label: "Reject", description: "add a reason with /reject <note>" }];
  }
  const dismiss: Choice<Response> = { value: { action: "decline" }, label: "Dismiss", description: "without an answer" };
  const [field, ...others] = interaction.fields ?? [];
  if (!field || others.length) return [{ value: { action: "write" }, label: "Answer", disabled: "it has several fields" }, dismiss];
  const { input } = field;
  if (input.type === "boolean") return [{ value: { action: "accept", answer: "yes" }, label: "Yes" }, { value: { action: "accept", answer: "no" }, label: "No" }, dismiss];
  if (input.type !== "choice" || input.multiple) {
    const options = input.type === "choice" ? input.options.map(({ value, label }) => label ?? value).join(", ") : "";
    return [{ value: { action: "write" }, label: "Write an answer", ...(options ? { description: `several of, with commas: ${oneLine(options)}` } : {}) }, dismiss];
  }
  return [
    ...input.options.map(({ value, label }): Choice<Response> => ({ value: { action: "accept", answer: value }, label: oneLine(label ?? value) })),
    ...(input.allowOther ? [{ value: { action: "write" }, label: "Something else" } satisfies Choice<Response>] : []),
    dismiss,
  ];
}
