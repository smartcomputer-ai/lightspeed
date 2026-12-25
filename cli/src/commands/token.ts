import { Command } from "commander";
import type { ConnectionOptions } from "../connection.js";
import { printLine, type Host } from "../output.js";
import { generateSecret } from "./shared.js";

export function tokenCommand(_globals: () => ConnectionOptions, host: Host = process): Command {
  const token = new Command("token").description("Generate a runtime token offline");
  token.command("generate-secret")
    .description("Print a new runtime token. Nothing is sent or saved; configure it on the runtime before you use it")
    .action(() => printLine(generateSecret("runtimeToken"), host.stdout));
  return token;
}
