import type { schema } from "@lightspeed-ai/platform-db";
export { resolveDistribution, ruleReaches, SCOPE_RANK } from "@lightspeed-ai/platform-shared";

/// Which managed universes a distribution rule reaches, and the locks
/// that serialize changes to what reaches them. A leaf module: shared vault
/// attachments and templates both need it, and each needs the other, so
/// nothing here imports either.

/// Serializes every change to where shared vaults apply (rules, choices,
/// vault deletion, universe creation and adoption, template vaults) with the
/// writes of the lists it computes. Distinct from the declared-universe
/// sync's key.
export const VAULT_ATTACHMENT_LOCK = 731845920115;
/// Serializes every change to which universes a template is linked to (rules,
/// choices, deletion, creation, adoption) with the link rows it writes.
///
/// Lock order: a transaction that takes both takes this one first, then
/// `VAULT_ATTACHMENT_LOCK`, because template links decide part of each
/// universe's shared vault list.
export const TEMPLATE_LINK_LOCK = 731845920116;

/// A universe the rules reach. `personal` is whether its organization is a
/// person's own.
export interface ManagedUniverse {
  id: string;
  lightspeedUniverseId: string;
  handle: string;
  organizationId: string;
  personal: boolean;
}

export function managedUniverse(universe: Pick<typeof schema.universes.$inferSelect, "id" | "lightspeedUniverseId" | "handle" | "organizationId">, personalUserId: string | null): ManagedUniverse {
  return { id: universe.id, lightspeedUniverseId: universe.lightspeedUniverseId, handle: universe.handle, organizationId: universe.organizationId, personal: personalUserId !== null };
}
