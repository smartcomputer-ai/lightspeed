/// Shared vaults in the demo: one every universe of the organization must
/// use, and several each universe's admins may choose. They hold nothing:
/// the demo shows where they apply, not what is in them. Seeded before the
/// templates, which list some of them.
import type { DemoStore, DemoVault, DemoVaultRule } from "../store";
import { SOFTWARE_FACTORY_UNIVERSE_ID } from "./software-factory";

const ORGANIZATION = "demo-organization";
const CREATED_AT_MS = Date.parse("2026-07-01T09:00:00.000Z");

const offered: DemoVaultRule = { scope: "deployment", organizationId: null, mode: "offered", position: 0 };

const VAULTS: Array<[handle: string, displayName: string, rules: DemoVaultRule[]]> = [
  ["platform-defaults", "Platform defaults", [{ scope: "organization", organizationId: ORGANIZATION, mode: "required", position: 0 }]],
  ["team-keys", "Team keys", [offered]],
  ["eu-models", "EU models", [offered]],
  ["github-apps", "GitHub apps", [offered]],
  ["analytics-keys", "Analytics keys", [offered]],
  ["research-apis", "Research APIs", [offered]],
  ["support-integrations", "Support integrations", [offered]],
  ["sandbox-keys", "Sandbox keys", [offered]],
];

export const vaultId = (handle: string) => `vault-${handle}`;

export function seedVaults(store: DemoStore): void {
  for (const [handle, displayName, rules] of VAULTS) {
    const vault: DemoVault = {
      view: { vaultId: vaultId(handle), handle, displayName, universes: 0, createdAtMs: CREATED_AT_MS, updatedAtMs: CREATED_AT_MS },
      providers: [],
      credentials: [],
      rules,
    };
    store.vaults.set(vault.view.vaultId, vault);
  }
  // The software factory chose two offered vaults, in this order.
  const factory = store.universe(SOFTWARE_FACTORY_UNIVERSE_ID);
  if (factory) factory.vaultChoices = [vaultId("team-keys"), vaultId("eu-models")];
}
