/// The demo deployment's model catalog: a short excerpt of the built-in
/// data, plus one site file that sets the default agent model, caps output
/// on one model, describes a LiteLLM gateway and denies its preview models.
import type {
  DeploymentModelCatalogReadResponse,
  ModelCatalogEntryView,
} from "@lightspeed-ai/sdk";

const MODELS_DEV = "builtin/models-dev.yaml";
const LIGHTSPEED = "builtin/lightspeed.yaml";
const SITE = "/etc/lightspeed/model-catalog/10-site.yaml";
const GATEWAY = "/etc/lightspeed/model-catalog/20-litellm.yaml";

/// Every listed field from one file.
function from(source: string, ...fields: string[]): Record<string, string> {
  return Object.fromEntries(fields.map((field) => [field, source]));
}

const GENERATED = ["name", "released", "limits.output", "limits.context", "input", "tools"];

const ENTRIES: ModelCatalogEntryView[] = [
  {
    key: "claude-opus-5",
    name: "Claude Opus 5",
    released: "2026-07-24",
    limits: { output: 64000, context: 1000000 },
    input: ["text", "image", "pdf"],
    tools: true,
    defaults: { maxOutputTokens: 32000 },
    fieldSources: { ...from(MODELS_DEV, ...GENERATED), ...from(SITE, "limits.output", "defaults.maxOutputTokens") },
  },
  {
    key: "claude-opus-5-5",
    name: "Claude Opus 5.5",
    released: "2026-09-22",
    limits: { output: 128000, context: 1000000 },
    input: ["text", "image", "pdf"],
    tools: true,
    fieldSources: from(MODELS_DEV, ...GENERATED),
  },
  {
    key: "claude-sonnet-5",
    name: "Claude Sonnet 5",
    released: "2026-06-29",
    limits: { output: 128000, context: 1000000 },
    input: ["text", "image", "pdf"],
    tools: true,
    fieldSources: from(MODELS_DEV, ...GENERATED),
  },
  {
    key: "deepseek-flash",
    match: [
      { pattern: "deepseek-v4-flash", source: LIGHTSPEED },
      { pattern: "deepseek-v4-flash-vision-exp", source: LIGHTSPEED },
    ],
    name: "DeepSeek V4.1 Flash 1017",
    released: "2026-10-17",
    limits: { output: 393216, context: 1048576 },
    input: ["text", "image"],
    tools: true,
    fieldSources: { ...from(MODELS_DEV, ...GENERATED), input: LIGHTSPEED },
  },
  {
    key: "deepseek-v4-pro",
    name: "DeepSeek V4 Pro",
    released: "2026-08-13",
    limits: { output: 32768, context: 131072 },
    input: ["text"],
    tools: true,
    fieldSources: { ...from(MODELS_DEV, ...GENERATED), input: LIGHTSPEED, "limits.context": GATEWAY, "limits.output": GATEWAY },
  },
  {
    key: "gpt-5.5",
    match: [
      { pattern: "gpt-5.4", source: LIGHTSPEED },
      { pattern: "gpt-5.4-mini", source: LIGHTSPEED },
      { pattern: "gpt-5.2", source: LIGHTSPEED },
    ],
    name: "GPT-5.5",
    released: "2026-04-23",
    limits: { input: 922000, output: 128000, context: 1050000 },
    input: ["text", "image", "pdf"],
    tools: true,
    reasoningEfforts: ["none", "low", "medium", "high", "xhigh"],
    defaults: { reasoningEffort: "medium" },
    fieldSources: {
      ...from(MODELS_DEV, ...GENERATED, "limits.input"),
      ...from(LIGHTSPEED, "reasoningEfforts", "defaults.reasoningEffort"),
    },
  },
  {
    key: "gpt-6.1-terra",
    name: "GPT-6.1 Terra",
    released: "2026-10-26",
    limits: { input: 922000, output: 128000, context: 1050000 },
    input: ["text", "image", "pdf"],
    tools: true,
    fieldSources: from(MODELS_DEV, ...GENERATED, "limits.input"),
  },
  {
    providerId: "anthropic",
    key: "claude-opus-5",
    pricing: { input: "5", output: "25", cacheRead: "0.5", cacheWrite: "6.25" },
    fieldSources: from(MODELS_DEV, "pricing.input", "pricing.output", "pricing.cacheRead", "pricing.cacheWrite"),
  },
  {
    providerId: "anthropic",
    key: "claude-sonnet-5",
    pricing: { input: "2", output: "10", cacheRead: "0.2", cacheWrite: "2.5" },
    fieldSources: from(MODELS_DEV, "pricing.input", "pricing.output", "pricing.cacheRead", "pricing.cacheWrite"),
  },
  {
    providerId: "litellm",
    key: "deepseek-v4-pro",
    limits: { context: 131072 },
    parallelToolCalls: false,
    pricing: { input: "0.4", output: "1.2" },
    fieldSources: from(GATEWAY, "limits.context", "parallelToolCalls", "pricing.input", "pricing.output"),
  },
  {
    providerId: "litellm",
    key: "*-preview",
    visibility: "denied",
    reason: "Preview models are not approved for production use.",
    fieldSources: from(GATEWAY, "visibility", "reason"),
  },
  {
    providerId: "openai",
    key: "*",
    apiKinds: ["openai:responses", "openai:completions"],
    fieldSources: { apiKinds: LIGHTSPEED },
  },
  {
    providerId: "openai",
    key: "gpt-4o",
    pricing: { input: "2.5", output: "10", cacheRead: "1.25" },
    visibility: "hidden",
    reason: "Legacy model family.",
    fieldSources: { ...from(MODELS_DEV, "pricing.input", "pricing.output", "pricing.cacheRead"), ...from(LIGHTSPEED, "visibility", "reason") },
  },
  {
    providerId: "openai",
    key: "gpt-transcribe",
    apiKinds: ["openai:audio-transcriptions"],
    visibility: "shown",
    fieldSources: from(LIGHTSPEED, "apiKinds", "visibility"),
  },
];

/// The catalog the runtime would report for the demo deployment.
export function demoModelCatalog(): DeploymentModelCatalogReadResponse {
  return {
    sources: [
      { name: MODELS_DEV, kind: "builtIn", revision: "529494573fbccece5b8c605a4a374eebdb450306" },
      { name: LIGHTSPEED, kind: "builtIn" },
      { name: SITE, kind: "deployment" },
      { name: GATEWAY, kind: "deployment" },
    ],
    providers: [
      { providerId: "litellm", deny: { patterns: ["*-preview", "*-exp"], source: GATEWAY } },
      { providerId: "openai", allow: { patterns: ["gpt-6*", "gpt-5.5*", "gpt-transcribe"], source: SITE } },
    ],
    models: ENTRIES.map((entry) => structuredClone(entry)),
  };
}
