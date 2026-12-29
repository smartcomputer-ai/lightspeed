import { type Command, InvalidArgumentError, Option } from "commander";
import type { AgentConfig, SessionEnvironment, SessionProfile, SessionStartParams, SessionView } from "@lightspeed-ai/sdk";
import { UsageError, type Host } from "../output.js";
import { loadApiSchema } from "./api-schema.js";
import { checkProfileId } from "./profile.js";
import { readJson } from "./profile-import.js";
import { id } from "./resource.js";
import { wholeNumber } from "./shared.js";

export interface ProfileFlags { profile?: string; revision?: number; follow?: boolean }
export interface PlaceFlags { environment?: string; directory?: string }
export interface ConfigFlags extends ProfileFlags, PlaceFlags { config?: string }

export function profileOptions(command: Command): Command {
  return command
    .addOption(new Option("--profile <id>", "Use this saved profile, at the revision it has now").argParser(checkProfileId))
    .addOption(new Option("--revision <number>", "Use this revision of the profile").argParser(wholeNumber).conflicts("follow"))
    .option("--follow", "Always use the latest revision of the profile");
}

/** What a new session uses, and where it works. */
export function configOptions(command: Command): Command {
  return placeOptions(profileOptions(command)
    .addOption(new Option("--config <file or JSON>", "Give the session a configuration of its own instead of a profile; - reads it from standard input").conflicts("profile")));
}

export function placeOptions(command: Command): Command {
  return command
    .addOption(new Option("--environment <id>", "Work on this environment, instead of the one in the profile").argParser(id))
    .addOption(new Option("--directory <path>", "Work in this directory. A relative path starts at the environment's root directory").argParser(directoryPath));
}

export function directoryPath(value: string): string {
  if (!value.trim()) throw new InvalidArgumentError("Not a directory.");
  return value;
}

export async function configFromFlags(flags: ConfigFlags, host: Pick<Host, "cwd" | "stdin">): Promise<Pick<SessionStartParams, "profile" | "config" | "environment">> {
  const profile = profileFromFlags(flags);
  const config = flags.config === undefined ? undefined : await readConfig(flags.config, host);
  const environment = placeFromFlags(flags);
  return { ...profile && { profile }, ...config && { config }, ...environment && { environment } };
}

export function profileFromFlags({ profile: profileId, revision, follow }: ProfileFlags): SessionProfile | undefined {
  if (profileId === undefined) {
    if (revision !== undefined || follow) throw new UsageError("--revision and --follow need --profile.");
    return undefined;
  }
  return { profileId, ...revision === undefined ? {} : { revision }, ...follow ? { follow } : {} };
}

export function placeFromFlags({ environment: environmentId, directory }: PlaceFlags): SessionEnvironment | undefined {
  if (environmentId === undefined && directory === undefined) return undefined;
  return { ...environmentId === undefined ? {} : { environmentId }, ...directory === undefined ? {} : { directory } };
}

export async function readConfig(source: string, host: Pick<Host, "cwd" | "stdin">): Promise<AgentConfig> {
  const { value } = await readJson(source, host);
  (await loadApiSchema()).check(value, { $ref: "AgentConfig" }, "The configuration");
  return value as AgentConfig;
}

/** `coder, revision 3, follows` */
export function describeProfile({ profile, configStatus }: Pick<SessionView, "profile" | "configStatus">): string | undefined {
  if (!profile) return undefined;
  const { profileId, revision, follow } = profile;
  return [profileId, ...[configStatus?.applied?.profileRevision ?? revision].flatMap(number => number == null ? [] : [`revision ${number}`]), ...follow ? ["follows"] : []].join(", ");
}
