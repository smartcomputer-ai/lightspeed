import { Command } from "commander";
import { chatCommand } from "./chat/command.js";
import { apiCommand } from "./commands/api.js";
import { connectCommand } from "./commands/connect.js";
import { credentialCommand } from "./commands/credential.js";
import { environmentCommand } from "./commands/environment.js";
import { mcpCommand } from "./commands/mcp.js";
import { modelCommand } from "./commands/model.js";
import { profileCommand } from "./commands/profile.js";
import { sessionCommand } from "./commands/session.js";
import type { CommandFactory } from "./commands/shared.js";
import { tokenCommand } from "./commands/token.js";
import { universeCommand } from "./commands/universe.js";
import { vaultCommand } from "./commands/vault.js";
import { workspaceCommand } from "./commands/workspace.js";
import type { ConnectionOptions } from "./connection.js";
import type { Host } from "./output.js";

/** In the order that help lists them. */
export const COMMANDS: readonly CommandFactory[] = [
  chatCommand, sessionCommand, profileCommand, workspaceCommand, environmentCommand, modelCommand, credentialCommand, mcpCommand,
  vaultCommand, universeCommand, connectCommand, tokenCommand, apiCommand,
];

/** The command line. Another package can pass its own commands, or its own version of one of these. */
export function buildProgram(version = "development", commands: readonly CommandFactory[] = COMMANDS, host: Host = process): Command {
  const program = new Command("lightspeed")
    .description("Lightspeed from the command line")
    .version(version)
    .option("--connection <name>", "use this saved connection")
    .option("--api-url <url>", "server address, instead of the saved one")
    .option("--token-file <file>", "read the token from this file for every request")
    .option("--universe <id or handle>", "work in this universe")
    .showHelpAfterError("Run with --help for usage.")
    .configureHelp({ showGlobalOptions: true });
  const globals = () => program.opts<ConnectionOptions>();
  for (const command of commands) program.addCommand(command(globals, host));
  inherit(program);
  return program;
}

/** Commands built on their own do not take over the program's settings by themselves. */
export function inherit(parent: Command): void {
  for (const command of parent.commands) {
    command.copyInheritedSettings(parent);
    inherit(command);
  }
}
