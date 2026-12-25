import type { LightspeedClient, UniverseVaultView } from "@lightspeed-ai/sdk";
import { openConnection, parseUuid, type Connection, type ConnectionOptions } from "../connection.js";
import { CliError, type Host } from "../output.js";
import { openUniverse } from "./shared.js";

/** The vault that a credential or provider command works in. */
export interface VaultScope { client: LightspeedClient; vault: string }

/** `shared` is the UUID or handle that `--vault` names. Without it, the command works in the selected universe's own vault. */
export async function openVault(globals: () => ConnectionOptions, shared: string | undefined, host: Host): Promise<VaultScope> {
  const connection = await openConnection(globals(), host.env);
  return { client: connection.client, vault: shared ?? await ownVault(connection) };
}

/** A universe's own vault has the universe's UUID. The vault list gives it for a handle, and needs only read access. */
export async function ownVault({ client, universe }: Pick<Connection, "client" | "universe">): Promise<string> {
  if (!universe) throw new CliError("No universe is selected. Choose one with `lightspeed universe use <id or handle>`, or pass --vault for a shared vault.");
  const id = parseUuid(universe) ?? (await client.listUniverseVaults()).vaults?.find(({ own }) => own)?.vaultId;
  if (id === undefined) throw new CliError("The universe's vault list does not contain its own vault.");
  return id;
}

/** Every vault of the selected universe with what it holds, in lookup order, and the names to show for them by UUID. */
export async function openAttachedVaults(
  globals: () => ConnectionOptions, shared: string | undefined, host: Host,
): Promise<{ vaults: UniverseVaultView[]; names: Map<string, string> }> {
  if (shared !== undefined) throw new CliError("--include-attached lists the shared vaults that a universe uses. Leave out --vault to list them.");
  const { client } = await openUniverse(globals, host);
  const { vaults = [] } = await client.listUniverseVaults();
  return { vaults, names: new Map(vaults.map(({ vaultId, own, handle }) => [vaultId, own ? "(own)" : handle ?? vaultId])) };
}
