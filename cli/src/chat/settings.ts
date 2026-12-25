import type { FeaturesConfig, GenerationConfig, ModelConfig, RunStartConfig, SessionConfig } from "@lightspeed-ai/sdk";
import { CliError, UsageError } from "../output.js";

/** What the person chose for this chat. Whatever is absent is left to the session, the model or the universe. */
export interface ChatSettings {
  model?: ModelConfig;
  effort?: string;
  maxTokens?: number;
  webSearch: boolean;
  webFetch: boolean;
  /** Grant no features at all: the model and its runs only. */
  bare: boolean;
}

export interface SettingFlags {
  provider?: string;
  apiKind?: string;
  model?: string;
  effort?: string;
  maxTokens?: string;
  webSearch?: boolean;
  webFetch?: boolean;
  bare?: boolean;
}

/** Flags win over LIGHTSPEED_CHAT_REASONING_EFFORT and LIGHTSPEED_CHAT_MAX_TOKENS. */
export function chatSettings(flags: SettingFlags, env: NodeJS.ProcessEnv = process.env): ChatSettings {
  const route = [flags.provider, flags.apiKind, flags.model];
  if (route.some(Boolean) && !route.every(Boolean)) throw new UsageError("--provider, --api-kind and --model belong together");
  const effort = parseEffort(flags.effort ?? env.LIGHTSPEED_CHAT_REASONING_EFFORT ?? "");
  const maxTokens = parseMaxTokens(flags.maxTokens ?? env.LIGHTSPEED_CHAT_MAX_TOKENS ?? "");
  return {
    ...(flags.model ? { model: { providerId: flags.provider!, apiKind: flags.apiKind!, model: flags.model } } : {}),
    ...(effort === undefined ? {} : { effort }),
    ...(maxTokens === undefined ? {} : { maxTokens }),
    webSearch: flags.webSearch ?? true,
    webFetch: flags.webFetch ?? true,
    bare: flags.bare ?? false,
  };
}

/** Undefined means the default. The server checks any other value against the model. */
export function parseEffort(value: string): string | undefined {
  const effort = value.trim().toLowerCase();
  if (effort === "" || effort === "default") return undefined;
  if (effort === "off") return "none";
  if (effort === "med") return "medium";
  if (!/^[a-z0-9_-]+$/.test(effort)) throw new CliError(`Invalid effort "${effort}". Use one such as low, medium, high or none, or default.`);
  return effort;
}

/** Undefined means the default. */
export function parseMaxTokens(value: string): number | undefined {
  const text = value.trim().toLowerCase();
  if (["", "default", "none", "off"].includes(text)) return undefined;
  const tokens = Number(text);
  if (!/^\d+$/.test(text) || tokens < 1 || tokens > 0xffff_ffff) throw new CliError(`Invalid token limit "${text}". Use a positive number, or default.`);
  return tokens;
}

/**
 * Features are off on the server unless a client grants them. The chat grants
 * a useful set: files with prompts, web access and timers. File tools appear
 * once a workspace is attached.
 */
export function sessionConfig(settings: ChatSettings): SessionConfig {
  const { webFetch } = settings;
  const webSearch = settings.webSearch && (!settings.model || ["openai:responses", "anthropic:messages"].includes(settings.model.apiKind));
  const features: FeaturesConfig = {
    vfs: { prompts: {} },
    timers: {},
    ...(webFetch || webSearch ? { web: { ...(webFetch ? { fetch: {} } : {}), ...(webSearch ? { search: {} } : {}) } } : {}),
  };
  return { ...runConfig(settings), ...(settings.bare ? {} : { features }) };
}

/**
 * A profile decides what its agent may do. A section sent along would replace
 * the profile's own, so only a chosen model goes with it. Effort and token
 * limit go with each run.
 */
export function profileOverrides({ model }: ChatSettings): SessionConfig | undefined {
  return model && { model };
}

export function runConfig(settings: ChatSettings): RunStartConfig {
  const generation: GenerationConfig = {
    ...(settings.maxTokens === undefined ? {} : { maxOutputTokens: settings.maxTokens }),
    ...(settings.effort === undefined ? {} : { reasoningEffort: settings.effort }),
  };
  return { ...(settings.model ? { model: settings.model } : {}), generation };
}
