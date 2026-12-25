import { randomBytes } from "node:crypto";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { createInterface } from "node:readline/promises";
import { text } from "node:stream/consumers";
import { type Command, InvalidArgumentError, Option } from "commander";
import { openConnection, parseCredential, parseUuid, type Connection, type ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, UsageError, type Host } from "../output.js";

/** What every command group is built from: the program's global flags and the process it runs in. */
export type CommandFactory = (globals: () => ConnectionOptions, host?: Host) => Command;

/** Open the chosen connection for a command that works in a universe. */
export async function openUniverse(globals: () => ConnectionOptions, host: Host): Promise<Connection & { universe: string }> {
  const connection = await openConnection(globals(), host.env);
  const { universe } = connection;
  if (!universe) throw new CliError("No universe is selected. Choose one with `lightspeed universe use <id or handle>`, or pass --universe.");
  return { ...connection, universe };
}

/** Add a subcommand that can print JSON. `--json` works on the group as well as on the command. */
export function subcommand(group: Command, name: string, description: string): Command {
  return group.command(name).description(description).option("--json", "Print JSON");
}

export function wantsJson(command: Command): boolean {
  return Boolean(command.optsWithGlobals().json);
}

// Values of options and arguments

const DURATION_UNITS: Record<string, number> = { "": 1, ms: 1, s: 1_000, m: 60_000, h: 3_600_000, d: 86_400_000, w: 604_800_000 };

export function durationMs(value: string): number {
  const [, amount, unit] = /^(\d+)(ms|s|m|h|d|w)?$/.exec(value) ?? [];
  const duration = Number(amount) * DURATION_UNITS[unit ?? ""]!;
  if (!(duration > 0) || !Number.isSafeInteger(Date.now() + duration)) throw new InvalidArgumentError("Use a positive number with ms, s, m, h, d or w, such as 7d.");
  return duration;
}

/** Collects a repeatable key=value option into one object. */
export function keyValue(pair: string, previous: Record<string, string> = {}): Record<string, string> {
  const split = pair.indexOf("=");
  if (split < 1) throw new InvalidArgumentError("Use key=value.");
  return { ...previous, [pair.slice(0, split)]: pair.slice(split + 1) };
}

/** Collects a repeatable option into a list. */
export function repeated(value: string, previous: string[] = []): string[] {
  return [...previous, value];
}

export function uuid(value: string): string {
  const parsed = parseUuid(value);
  if (!parsed) throw new InvalidArgumentError("Not a UUID.");
  return parsed;
}

export function trueOrFalse(value: string): boolean {
  if (value !== "true" && value !== "false") throw new InvalidArgumentError("Use true or false.");
  return value === "true";
}

/** A whole number, such as a revision or a limit. */
export function wholeNumber(value: string): number {
  const number = Number(value);
  if (!/^\d+$/.test(value) || !Number.isSafeInteger(number)) throw new InvalidArgumentError("Use a whole number.");
  return number;
}

/** Have someone type the handle of what is about to go for good, such as `this universe`. */
export async function confirmDeletion(handle: string, what: string, { stdin, stderr }: Host): Promise<void> {
  if (!stdin.isTTY) throw new CliError("Without a terminal to confirm in, deleting needs --yes.");
  const lines = createInterface({ input: stdin, output: stderr });
  const closed = new AbortController();
  lines.once("close", () => closed.abort());
  const answer = await lines.question(escapeControls(`Type ${handle} to permanently delete ${what}: `), { signal: closed.signal }).catch(() => "");
  // An open reader would keep the program running.
  lines.close();
  if (answer.trim() !== handle) throw new CliError("Not deleted: the handle did not match.");
}

// Files

/** Refuses a file that is not UTF-8. Replacing the bytes that do not fit would change a secret unnoticed. */
export async function readTextFile(path: string, host: Pick<Host, "cwd">): Promise<string> {
  const file = resolve(host.cwd(), path);
  let bytes: Uint8Array;
  try { bytes = await readFile(file); }
  catch (error) { throw new CliError(`Cannot read ${file}: ${error instanceof Error ? error.message : error}`); }
  try { return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes); }
  catch { throw new CliError(`Cannot read ${file}: it is not UTF-8 text.`); }
}

export async function readJsonFile(path: string, host: Host): Promise<unknown> {
  const contents = await readTextFile(path, host);
  try { return JSON.parse(contents); }
  catch (error) { throw new CliError(`${path} is not valid JSON: ${error instanceof Error ? error.message : error}`); }
}

/** A secret never comes from the command line, where other processes and the shell's history would see it. */
export interface SecretSource { secretEnv?: string; secretFile?: string; secretStdin?: boolean }

export function secretOptions(command: Command): Command {
  return command
    .addOption(new Option("--secret-env <variable>", "Read the secret from this environment variable").conflicts(["secretFile", "secretStdin"]))
    .addOption(new Option("--secret-file <path>", "Read the secret from this file, such as a mounted secret").conflicts("secretStdin"))
    .option("--secret-stdin", "Read the secret from standard input");
}

export async function readSecret({ secretEnv, secretFile, secretStdin }: SecretSource, host: Host): Promise<string> {
  if (secretEnv !== undefined) {
    const value = host.env[secretEnv];
    if (value === undefined) throw new CliError(`${secretEnv} is not set.`);
    return parseCredential(value);
  }
  if (secretFile !== undefined) return parseCredential(await readTextFile(secretFile, host));
  if (secretStdin) return parseCredential(await text(host.stdin));
  throw new UsageError("Say where the secret comes from: --secret-env, --secret-file or --secret-stdin.");
}

/** Prefix and random bytes of the keys whose secret can be made up front. */
const KEY_SECRETS = { runtimeToken: ["lsr_", 32], registrationKey: ["lsrk_", 32], serviceUserKey: ["lsa_", 48] } as const;

export function generateSecret(kind: keyof typeof KEY_SECRETS): string {
  const [prefix, bytes] = KEY_SECRETS[kind];
  return prefix + randomBytes(bytes).toString("base64url");
}
