import type { AgentConfig, ModelConfig, RunModelOptions, RunStartConfig } from "@lightspeed-ai/sdk";
import { CliError, UsageError } from "../output.js";

/** What the person chose for this chat. Whatever is absent is left to the session, the model or the universe. */
export interface ChatSettings {
  model?: ModelConfig;
  effort?: string;
  maxTokens?: number;
  webSearch: boolean;
  webFetch: boolean;
  /** Grant nothing at all: only the model. */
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
 * What a new session can do when neither a profile nor a configuration says so. On the
 * server, everything is off unless a client grants it. The chat grants a useful
 * set: web access, timers, and files with their instructions. Those are on the
 * session's environment if it has one, and otherwise in workspaces that are
 * attached later.
 */
export function defaultConfig(settings: ChatSettings, onEnvironment: boolean): AgentConfig {
  const { model, webFetch, bare } = settings;
  const webSearch = settings.webSearch && (!model || ["openai:responses", "anthropic:messages"].includes(model.apiKind));
  return {
    ...(model ? { model } : {}),
    ...(bare ? {} : {
      ...(onEnvironment ? { environmentUse: { access: "exec", instructions: true, skills: true } } : { workspaces: { instructions: true } }),
      tools: { timers: true, ...(webFetch ? { webFetch } : {}), ...(webSearch ? { webSearch: {} } : {}) },
    }),
  };
}

/** The choices travel with each run and change nothing about the session, which may use a profile. */
export function runConfig({ model, effort, maxTokens }: ChatSettings): RunStartConfig | undefined {
  const options: RunModelOptions = {
    ...(maxTokens === undefined ? {} : { maxOutputTokens: maxTokens }),
    ...(effort === undefined ? {} : { reasoningEffort: effort }),
  };
  const chosen = { ...(model ? { model } : {}), ...(Object.keys(options).length ? { options } : {}) };
  return Object.keys(chosen).length ? chosen : undefined;
}
