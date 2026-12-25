import { text } from "node:stream/consumers";
import type { Command } from "commander";
import type { RequestHeader } from "@lightspeed-ai/sdk";
import { CliError, UsageError, type Host } from "../output.js";
import { readTextFile } from "./shared.js";

/** Flags write `needs-reauth` where the API has `needsReauth`. */
export function camelCase(value: string): string {
  return value.replace(/-(\w)/g, (_match, letter: string) => letter.toUpperCase());
}

/** `--name` and `--no-name` for a setting that is left alone when neither is given. */
export function onOrOff(command: Command, name: string, on: string, off: string): Command {
  const flag = (value: boolean) => (_value: unknown, previous?: boolean) => {
    if (previous === !value) throw new UsageError(`Choose either --${name} or --no-${name}.`);
    return value;
  };
  return command.option(`--${name}`, on, flag(true)).option(`--no-${name}`, off, flag(false));
}

/** Header names that carry a secret, so their value must come from a credential. */
const SECRET_HEADERS = ["api-key", "proxy-authorization", "x-api-key"];

/** The values of `--header` and `--header-credential`. Errors never repeat a value, as it may be a secret in the wrong place. */
export function requestHeaders(literals: string[] = [], credentials: string[] = []): Record<string, RequestHeader> {
  const headers: [name: string, header: RequestHeader][] = [];
  const add = (flag: string, entry: string, header: (value: string) => RequestHeader) => {
    const split = entry.indexOf("=");
    const name = entry.slice(0, Math.max(split, 0)).trim();
    if (!name) throw new CliError(`${flag} needs a header name and a value, as in NAME=VALUE.`);
    if (headers.some(([existing]) => existing.toLowerCase() === name.toLowerCase())) throw new CliError(`The header ${name} is given more than once.`);
    headers.push([name, header(entry.slice(split + 1))]);
  };
  for (const entry of literals) add("--header", entry, value => ({ type: "literal", value }));
  const secret = headers.find(([name]) => SECRET_HEADERS.includes(name.toLowerCase()))?.[0];
  if (secret !== undefined) {
    throw new CliError(`The header ${secret} carries a secret, and everyone who can read this configuration sees a plain value. Save the value as a token credential and pass --header-credential ${secret}=CREDENTIAL_ID.`);
  }
  for (const entry of credentials) add("--header-credential", entry, value => ({ type: "credential", credentialId: value.trim() }));
  return Object.fromEntries(headers);
}

/** Where a command reads a secret from. */
export interface SecretText { env?: string; file?: string; stdin?: boolean }

/**
 * Read a secret of any form, such as a key of several lines, or undefined if no source is given.
 * A variable is taken as it is; a file and standard input lose the whitespace around the secret unless `verbatim`.
 */
export async function readSecretText({ env, file, stdin }: SecretText, name: string, host: Host, verbatim = false): Promise<string | undefined> {
  let secret: string | undefined;
  if (env !== undefined) {
    secret = host.env[env];
    if (secret === undefined) throw new CliError(`${env} is not set.`);
  } else if (file !== undefined || stdin) {
    secret = file === undefined ? await text(host.stdin) : await readTextFile(file, host);
    if (secret.includes("\ufffd")) throw new CliError(`The ${name} is not UTF-8 text.`);
    if (!verbatim) secret = secret.trim();
  }
  if (secret !== undefined && !secret.trim()) throw new CliError(`The ${name} is empty.`);
  return secret;
}

/** The former `login` commands. They take whatever they used to take, and send nothing. */
export function signInElsewhere(group: Command, pointer: string): void {
  group.command("login").description("Not available: sign-in happens in the Platform").argument("[ignored...]").allowUnknownOption()
    .action(() => { throw new CliError(pointer); });
}
