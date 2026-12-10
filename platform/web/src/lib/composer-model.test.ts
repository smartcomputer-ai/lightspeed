import { expect, it } from "vitest";
import type { ModelOption } from "@/api";
import { composerModelChoice, configWithRunChoice, effortLabel, normalizeRunChoice } from "./composer-model";

const anthropicEfforts = [{ apiKind: "anthropic:messages", reasoningEfforts: ["none", "low", "medium", "high", "xhigh", "max"] }];

const option = (providerId: string, apiKind: string, model: string, reasoningEfforts?: string[]): ModelOption => ({
  providerId, apiKind, model, displayName: model.toUpperCase(),
  capabilities: reasoningEfforts ? { reasoningEfforts } : {}, source: "provider", fetchedAtMs: 0,
});

it("lists only the session's pinned route, with the session model first", () => {
  const config = { model: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-opus-5" } };
  const choice = composerModelChoice(config, [
    option("anthropic", "anthropic:messages", "claude-sonnet-5"),
    option("openai", "openai:responses", "gpt-6.2-sol"),
  ], {}, anthropicEfforts)!;
  expect(choice.models.map((model) => model.model)).toEqual(["claude-opus-5", "claude-sonnet-5"]);
  // Without the model's own efforts, its API kind's vocabulary is offered.
  expect(choice.efforts).toEqual(["none", "low", "medium", "high", "xhigh", "max"]);
  expect(choice.options).toBeUndefined();
});

it("sends only the fields that differ from the session and leaves other generation settings alone", () => {
  const config = {
    model: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6.2-sol" },
    generation: { reasoningEffort: "high", processingTier: "flex" },
  };
  const choice = composerModelChoice(config, [option("openai", "openai:responses", "gpt-6.2-sol", ["low", "high"])], {
    model: "gpt-6.2-sol", reasoningEffort: "low",
  })!;
  expect(choice.options).toEqual({ reasoningEffort: "low" });
  expect(choice.efforts).toEqual(["low", "high"]);
  expect(normalizeRunChoice({ model: "gpt-6.2-sol", reasoningEffort: "low" }, choice.session))
    .toEqual({ reasoningEffort: "low" });
  // The session's processing tier is kept when the choice is saved.
  expect(configWithRunChoice(config, choice)).toEqual({
    model: config.model,
    generation: { reasoningEffort: "low", processingTier: "flex" },
  });
});

it("keeps a custom model the provider did not list", () => {
  const config = { model: { providerId: "local", apiKind: "openai:completions", model: "qwen" } };
  const choice = composerModelChoice(config, [], { model: "qwen-large" })!;
  expect(choice.models.map((model) => model.model)).toEqual(["qwen", "qwen-large"]);
  expect(choice.options).toEqual({ model: { providerId: "local", apiKind: "openai:completions", model: "qwen-large" } });
  expect(composerModelChoice({}, [], {})).toBeNull();
  expect(effortLabel(undefined)).toBe("Default");
  expect(effortLabel("xhigh")).toBe("Extra high");
});

it("offers the API kind's vocabulary when the model's efforts are unknown, and none without one", () => {
  const config = { model: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-opus-5" } };
  const known = composerModelChoice(config, [option("anthropic", "anthropic:messages", "claude-opus-5", ["low", "high"])], {}, anthropicEfforts)!;
  expect(known.efforts).toEqual(["low", "high"]);
  expect(composerModelChoice(config, [], {}, anthropicEfforts)!.efforts).toEqual(anthropicEfforts[0]!.reasoningEfforts);
  expect(composerModelChoice(config, [], {})!.efforts).toEqual([]);
});

it("reports the chosen model's input types and defaults, and none when unknown", () => {
  const config = { model: { providerId: "openai", apiKind: "openai:completions", model: "reader" } };
  const models: ModelOption[] = [
    { ...option("openai", "openai:completions", "reader"), inputTypes: ["text", "image"], defaults: { reasoningEffort: "medium" } },
    option("openai", "openai:completions", "unknown"),
  ];
  const session = composerModelChoice(config, models, {})!;
  expect(session.inputTypes).toEqual(["text", "image"]);
  expect(session.modelDefaults).toEqual({ reasoningEffort: "medium" });
  // The per-message model decides, not the session's.
  const switched = composerModelChoice(config, models, { model: "unknown" })!;
  expect(switched.inputTypes).toBeUndefined();
  expect(switched.modelDefaults).toEqual({});
});

it("summarizes each model's limit and price for the menu", () => {
  const config = { model: { providerId: "openai", apiKind: "openai:responses", model: "gpt-6-sol" } };
  const choice = composerModelChoice(config, [{
    ...option("openai", "openai:responses", "gpt-6-sol"),
    capabilities: { maxInputTokens: 922_000 }, pricing: { input: "2", output: "10" }, inputTypes: ["text", "image"],
  }], {})!;
  expect(choice.models).toEqual([{ model: "gpt-6-sol", displayName: "GPT-6-SOL", description: "922k input · $2/$10 · no PDFs" }]);
});
