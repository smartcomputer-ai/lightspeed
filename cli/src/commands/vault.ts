import { Command, Option } from "commander";
import { openConnection, type ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, type Host } from "../output.js";
import { id } from "./resource.js";
import { confirmDeletion, keyValue, subcommand, uuid, wantsJson } from "./shared.js";

type Metadata = Record<string, string>;

export function vaultCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const vault = new Command("vault").alias("vaults").description("Manage shared vaults, whose credentials and model providers universes can be given")
    .option("--json", "Print JSON");
  const { stdout } = host;
  const open = async () => (await openConnection(globals(), host.env)).client;

  subcommand(vault, "create", "Create a shared vault. An existing vault with this handle is returned unchanged")
    .argument("<handle>", "Name unique in the deployment: lowercase letters, digits and hyphens")
    .option("--id <uuid>", "UUID of the new vault; generated when omitted", uuid)
    .option("--display-name <name>", "Name shown to people")
    .option("--metadata <key=value>", "Descriptive metadata (repeatable)", keyValue)
    .action(async (handle: string, { id: vaultId, displayName, metadata }: { id?: string; displayName?: string; metadata?: Metadata }, command: Command) => {
      const response = await (await open()).createVault({ handle, vaultId, displayName, metadata });
      if (wantsJson(command)) return printJson(response, stdout);
      if (!response.created) printLine("A vault with this handle exists; it is unchanged.", stdout);
      printRecord(response.vault, stdout);
    });

  subcommand(vault, "list", "List shared vaults, with how many universes use each")
    .option("--metadata <key=value>", "Only vaults with this metadata (repeatable)", keyValue)
    .action(async ({ metadata }: { metadata?: Metadata }, command: Command) => {
      const response = await (await open()).listVaults({ metadata });
      if (wantsJson(command)) return printJson(response, stdout);
      printTable(response.vaults ?? [], [["handle", "HANDLE"], ["displayName", "NAME"], ["universes", "UNIVERSES"], ["vaultId", "UUID"]], "No shared vaults.", stdout);
    });

  subcommand(vault, "read", "Read a shared vault")
    .argument("<vault>", "Handle or UUID", id)
    .action(async (target: string, _options: unknown, command: Command) => {
      const response = await (await open()).readVault(target);
      if (wantsJson(command)) printJson(response.vault, stdout);
      else printRecord(response.vault, stdout);
    });

  subcommand(vault, "put", "Change a shared vault's handle, display name or metadata. What is left out stays")
    .argument("<vault>", "Handle or UUID", id)
    .option("--handle <handle>", "New handle. Requests with the previous one stop reaching the vault")
    .option("--display-name <name>", "Name shown to people")
    .addOption(new Option("--metadata <key=value>", "Replace the metadata with this (repeatable)").argParser<Metadata>(keyValue).conflicts("clearMetadata"))
    .option("--clear-metadata", "Remove all metadata")
    .action(async (target: string, options: { handle?: string; displayName?: string; metadata?: Metadata; clearMetadata?: boolean }, command: Command) => {
      const { handle, displayName, metadata, clearMetadata } = options;
      const response = await (await open()).putVault(target, { handle, displayName, metadata: clearMetadata ? {} : metadata });
      if (wantsJson(command)) printJson(response.vault, stdout);
      else printRecord(response.vault, stdout);
    });

  subcommand(vault, "delete", "Delete a shared vault with every credential and provider in it. Refused while a universe uses it")
    .argument("<vault>", "Handle or UUID", id)
    .option("--yes", "Do not ask to type the vault's handle")
    .action(async (target: string, { yes }: { yes?: boolean }, command: Command) => {
      const client = await open();
      const { vault: { vaultId, handle } } = await client.readVault(target);
      if (!yes) await confirmDeletion(handle, "this vault and every credential in it", host);
      const response = await client.deleteVault(vaultId);
      if (wantsJson(command)) return printJson(response, stdout);
      printLine(escapeControls(response.deleted ? `Deleted vault ${handle}.` : `Vault ${handle} was already deleted.`), stdout);
    });

  return vault;
}
