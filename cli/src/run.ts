import { readFileSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { type Command, CommanderError } from "commander";
import { LightspeedApiError, LightspeedParameterError, LightspeedTransportError } from "@lightspeed-ai/sdk";
import { errorText } from "./chat/session.js";
import { clean } from "./chat/ui/text.js";
import { parseEnvFile } from "./env-file.js";
import { CliError, UsageError } from "./output.js";

/** Read the nearest .env file, from this directory upwards. What the environment already sets wins. One that cannot be read is left alone: most commands do without. */
export function loadEnvFile(directory = process.cwd()): void {
  for (let current = directory; ; current = dirname(current)) {
    const file = join(current, ".env");
    try {
      // Python projects often have a directory of this name.
      if (!statSync(file).isDirectory()) {
        for (const [name, value] of parseEnvFile(readFileSync(file, "utf8"), process.env)) process.env[name] ??= value;
        return;
      }
    } catch (error) {
      if (!["ENOENT", "ENOTDIR"].includes((error as NodeJS.ErrnoException).code ?? "")) return;
    }
    if (dirname(current) === current) return;
  }
}

/** Run a command line. Expected problems end with a message, anything else with its stack trace. Wrong usage ends with exit code 2. */
export async function run(program: Command, argv: readonly string[] = process.argv): Promise<void> {
  overrideExit(program);
  // Another program may stop reading early, as `head` does. The command still finishes its work.
  for (const stream of [process.stdout, process.stderr]) stream.on("error", (error: NodeJS.ErrnoException) => { if (error.code !== "EPIPE") throw error; });
  try {
    await program.parseAsync(argv);
  } catch (error) {
    // The parser has printed the message, or the help that was asked for.
    if (error instanceof CommanderError) {
      process.exitCode = error.exitCode === 0 ? 0 : 2;
      return;
    }
    const expected = [CliError, LightspeedApiError, LightspeedParameterError, LightspeedTransportError].some(kind => error instanceof kind);
    process.stderr.write(`${clean(expected ? `Error: ${errorText(error)}` : error instanceof Error ? error.stack ?? error.message : String(error))}\n`);
    process.exitCode = error instanceof UsageError ? 2 : 1;
  }
}

function overrideExit(command: Command): void {
  command.exitOverride();
  for (const child of command.commands) overrideExit(child);
}
