import { randomUUID } from "node:crypto";
import { setTimeout as sleep } from "node:timers/promises";
import { Command, Option } from "commander";
import { LightspeedApiError, type DeletedUniverseView, type LightspeedClient, type UniverseVaultListResponse } from "@lightspeed-ai/sdk";
import { openConnection, parseUuid, resolveUniverse, universeStatus, updateConnections, type Connection, type ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, type Host } from "../output.js";
import { printUniverseStatus, universeJson } from "./connect.js";
import { confirmDeletion, durationMs, keyValue, repeated, subcommand, trueOrFalse, uuid, wantsJson } from "./shared.js";

export interface CreateUniverseOptions {
  id: string;
  handle?: string;
  name?: string;
  protected?: boolean;
  expiresAtMs?: number;
  metadata: Record<string, string>;
  vault?: string[];
}

/** Another way to create a universe. Returns undefined where the runtime creates it. */
export type CreateUniverse = (connection: Connection, options: CreateUniverseOptions, command: Command) => Promise<object | undefined>;

export function universeCommand(globals: () => ConnectionOptions, host: Host = process, createElsewhere?: CreateUniverse): Command {
  const universe = new Command("universe").alias("universes").description("Select and administer runtime universes").option("--json", "Print JSON");
  const command = (name: string, description: string) => subcommand(universe, name, description);
  const { env, stdout } = host;
  const open = () => openConnection(globals(), env);
  const show = (value: object, command: Command) => wantsJson(command) ? printJson(value, stdout) : printRecord(value, stdout);

  command("list", "List universes; * marks the active one")
    .option("--deleted", "Show the permanent records of deleted universes")
    .option("--metadata <key=value>", "Only universes with this metadata (repeatable)", keyValue)
    .action(async ({ deleted, metadata }: { deleted?: boolean; metadata?: Record<string, string> }, command: Command) => {
      const { client, universe: selected } = await open();
      if (deleted) {
        const universes: DeletedUniverseView[] = [];
        for (let after: string | undefined; ;) {
          const page = await client.listDeletedUniverses({ after });
          universes.push(...page.universes.filter(item => Object.entries(metadata ?? {}).every(([key, value]) => item.metadata?.[key] === value)));
          if (!(after = page.nextAfter ?? undefined)) break;
        }
        if (wantsJson(command)) return printJson({ universes }, stdout);
        for (const { universeId, handle, deletedAtMs } of universes) printLine(escapeControls(`${universeId}  ${handle}  deleted ${deletedAtMs}`), stdout);
        return;
      }
      const { universes = [] } = await client.listUniverses({ metadata });
      // The selection may be a handle; the listing gives its UUID.
      const listed = universes.map(item => ({ ...item, active: selected !== undefined && (item.universeId === selected || item.handle === selected) }));
      if (wantsJson(command)) {
        const activeUniverseId = listed.find(({ active }) => active)?.universeId ?? (selected === undefined ? undefined : parseUuid(selected)) ?? null;
        return printJson({ universes: listed, activeUniverseId }, stdout);
      }
      printLine(listed.length ? "  UUID                                  HANDLE  PROTECTED  EXPIRES" : "No universes found.", stdout);
      for (const { active, universeId, handle, deletion, protected: guarded, expiresAtMs } of listed) {
        printLine(escapeControls(`${active ? "*" : " "} ${universeId}  ${handle}${deletion ? "  (deleting)" : ""}  ${guarded ?? false}  ${expiresAtMs ?? "never"}`), stdout);
      }
    });

  command("status", "Show the active universe's UUID and current handle")
    .action(async (_options: unknown, command: Command) => {
      const status = await universeStatus(await open());
      if (wantsJson(command)) printJson(universeJson(status), stdout);
      else printUniverseStatus("Universe", status, stdout);
    });

  command("use", "Save this connection's universe selection")
    .argument("<target>", "UUID or handle")
    .action(async (target: string, _options: unknown, command: Command) => {
      const connection = await open();
      const { name } = connection;
      if (name === undefined) throw new CliError("Save and select a connection before `universe use`. Use --universe with a connection from the environment.");
      const universeId = await resolveUniverse(connection, target);
      await updateConnections(env, saved => {
        const entry = Object.hasOwn(saved.connections, name) ? saved.connections[name] : undefined;
        if (!entry) throw new CliError("The connection was removed.");
        return { ...saved, connections: { ...saved.connections, [name]: { ...entry, universe: universeId } } };
      });
      if (wantsJson(command)) printJson({ universeId, connection: name }, stdout);
      else printLine(escapeControls(`Selected universe ${universeId}.`), stdout);
    });

  command("create", "Create a universe; does not change the selected universe")
    .option("--handle <handle>", "Name unique in the deployment; derived from the UUID when omitted")
    .option("--id <uuid>", "UUID of the new universe; random when omitted", uuid)
    .option("--name <name>", "Name shown to people")
    .option("--protected [boolean]", "Refuse deletion until the universe is unprotected", trueOrFalse)
    .option("--expires-in <duration>", "Delete the universe after this time, such as 12h or 7d", durationMs)
    .option("--metadata <key=value>", "Descriptive metadata (repeatable)", keyValue)
    .option("--vault <vault>", "Shared vault the universe uses, by handle or UUID (repeatable, in lookup order after its own vault). Direct runtime connections only", repeated)
    .action(async ({ expiresIn, ...given }: Partial<CreateUniverseOptions> & { expiresIn?: number }, command: Command) => {
      const options = { ...given, id: given.id ?? randomUUID(), metadata: given.metadata ?? {}, expiresAtMs: expiresIn === undefined ? undefined : Date.now() + expiresIn };
      const connection = await open();
      const created = await createElsewhere?.(connection, options, command);
      if (created) return show(created, command);
      const { client, serverKind } = connection;
      if (serverKind === "platform") throw new CliError("This command creates universes on a direct runtime connection only. A Platform universe belongs to an organization; create it in Platform.");
      const { id, handle, name, metadata, expiresAtMs, vault: vaults, protected: guarded = false } = options;
      const response = await client.createUniverse(id, { handle, metadata, protected: guarded, expiresAtMs, vaults });
      // Creation takes no display name, and leaves an existing universe as it is.
      if (name !== undefined && response.created) {
        try { response.universe = (await client.putUniverseConfiguration(id, { displayName: name })).universe; }
        catch (error) { throw new CliError(`Created universe ${id}, but could not name it: ${error instanceof Error ? error.message : error}`, { cause: error }); }
      }
      if (wantsJson(command)) printJson(response, stdout);
      else printLine(escapeControls(`${response.universe.universeId}  ${response.universe.handle}`), stdout);
    });

  command("read", "Read a universe and its resource counts")
    .argument("<target>", "UUID or handle")
    .action(async (target: string, _options: unknown, command: Command) => show((await (await open()).client.readUniverse(target)).universe, command));

  command("delete", "Close a universe to use at once and remove its resources in the background")
    .argument("<target>", "UUID or handle")
    .addOption(new Option("--wait [duration]", "Wait until everything is removed, for up to this time").argParser(durationMs).preset("5m"))
    .option("--yes", "Do not ask to type the handle")
    .action(async (target: string, { wait, yes }: { wait?: number; yes?: boolean }, command: Command) => {
      const { client } = await open();
      const read = (universe: string) => client.readUniverse(universe).then(response => response.universe, (error: unknown) => {
        if (error instanceof LightspeedApiError && error.kind === "gone") return error.data;
        throw error;
      });
      const found = await read(target);
      if (!("universeId" in found)) {
        if (!found.deletedUniverse) throw new CliError("The universe is gone, but the deployment did not say which one it was.");
        return show({ universeId: found.deletedUniverse.universeId, state: "deleted" }, command);
      }
      const { universeId, handle } = found;
      if (!yes) await confirmDeletion(handle, "this universe", host);
      const response = await client.deleteUniverse(universeId);
      const deadline = Date.now() + (wait ?? 0);
      while (wait !== undefined && response.state !== "deleted") {
        if (await isDeleted(client, universeId)) { response.state = "deleted"; break; }
        if (Date.now() >= deadline) throw new CliError(`Universe ${universeId} is still being deleted. Stopped waiting.`);
        await sleep(Math.min(1_000, deadline - Date.now()));
      }
      show(response, command);
    });

  const configure = (name: string, description: string, configuration: { protected: boolean }) => command(name, description)
    .argument("<target>", "UUID or handle")
    .action(async (target: string, _options: unknown, command: Command) => show((await (await open()).client.putUniverseConfiguration(target, configuration)).universe, command));
  configure("protect", "Refuse deletion until the universe is unprotected", { protected: true });
  configure("unprotect", "Allow deletion and expiry again", { protected: false });

  command("set-expiry", "Delete the universe after a time from now, or never")
    .argument("<target>", "UUID or handle")
    .argument("<duration>", "such as 12h or 7d, or never", value => value === "never" ? null : durationMs(value))
    .action(async (target: string, duration: number | null, _options: unknown, command: Command) => {
      const { client } = await open();
      show((await client.putUniverseExpiry(target, { expiresAtMs: duration === null ? null : Date.now() + duration })).universe, command);
    });

  subcommand(command("metadata", "Manage descriptive metadata"), "put", "Replace all metadata; no entries clear it")
    .argument("<target>", "UUID or handle")
    .argument("[key=value...]", "every entry to keep", keyValue)
    .action(async (target: string, metadata: Record<string, string>, _options: unknown, command: Command) =>
      // Without entries the parser gives an empty list.
      show((await (await open()).client.putUniverseConfiguration(target, { metadata: { ...metadata } })).universe, command));

  command("set-handle", "Rename a universe. Requests and URLs with the previous handle stop reaching it")
    .argument("<target>", "UUID or handle")
    .argument("<handle>", "the new handle")
    .action(async (target: string, handle: string, _options: unknown, command: Command) => {
      const response = await (await open()).client.putUniverseHandle(target, { handle });
      if (wantsJson(command)) printJson(response, stdout);
      else printLine(escapeControls(`${response.universe.universeId}  ${response.universe.handle}`), stdout);
    });

  const vaults = command("vaults", "Read or set the vaults a universe uses: its own, then the shared vaults its credentials and model providers are also looked up in").alias("vault");
  const showVaults = (response: UniverseVaultListResponse, command: Command) => {
    if (wantsJson(command)) return printJson(response, stdout);
    printTable((response.vaults ?? []).map(({ position, own, handle, vaultId }) => ({ position, vault: own ? "(own)" : handle ?? "", vaultId })),
      [["position", "#"], ["vault", "VAULT"], ["vaultId", "UUID"]], "No vaults.", stdout);
  };
  subcommand(vaults, "read", "List the universe's vaults in lookup order")
    .argument("<target>", "UUID or handle")
    .action(async (target: string, _options: unknown, command: Command) => {
      const { client } = await openConnection({ ...globals(), universe: target }, env);
      showVaults(await client.listUniverseVaults(), command);
    });
  subcommand(vaults, "set", "Replace the universe's shared vaults, in lookup order after its own; none detaches them all. Refused while an MCP server or environment binding still uses one that would go")
    .argument("<target>", "UUID or handle")
    .argument("[vault...]", "handles or UUIDs")
    .action(async (target: string, vaults: string[], _options: unknown, command: Command) => {
      const { client, serverKind } = await open();
      if (serverKind === "platform") {
        throw new CliError("Through Platform a universe's shared vaults follow the vault rules. Choose from the vaults it is offered with `vaults` in a universe document, or in the universe's settings.");
      }
      showVaults(await client.putUniverseVaults(target, { vaults }), command);
    });

  return universe;
}

/** Whether a deletion that was accepted is complete. */
async function isDeleted(client: LightspeedClient, universeId: string): Promise<boolean> {
  const refusal = (error: unknown) => error instanceof LightspeedApiError ? error.kind : undefined;
  try { await client.readUniverse(universeId); return false; }
  catch (error) {
    if (refusal(error) === "gone") return true;
    if (refusal(error) !== "notFound") throw error;
  }
  // The Platform hides the universe as soon as its deletion begins, but answers a repeated request until it is done.
  try { return (await client.deleteUniverse(universeId)).state === "deleted"; }
  catch (error) { if (refusal(error) === "notFound") return true; throw error; }
}
