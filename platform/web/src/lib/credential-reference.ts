/// How an editor names a credential it references: by credential id and the
/// vault holding it. A universe reaches its own vault and the shared vaults
/// attached to it, and two of them may each hold a credential with the same id, so
/// an editor that keeps only the credential id would let the runtime pick the vault
/// again on every save. These helpers keep the stored vault until the user
/// picks a different credential.
import type { CredentialOption } from "@/api";

/// A stored reference to a credential. `vault` is the id of the vault holding it;
/// the runtime always fills it on reads.
export interface CredentialReference {
  credentialId: string;
  vault?: string | null;
}

/// Whether `option` is the credential `reference` names. A vault missing on either
/// side matches any vault: a picker's fixtures may omit it.
export function credentialOptionMatches(
  option: Pick<CredentialOption, "credentialId" | "vault">,
  reference: CredentialReference,
): boolean {
  return option.credentialId === reference.credentialId &&
    (!option.vault || !reference.vault || option.vault === reference.vault);
}

/// The option `reference` names, if the picker offers it.
export function matchingCredentialOption<Option extends Pick<CredentialOption, "credentialId" | "vault">>(
  options: readonly Option[],
  reference: CredentialReference,
): Option | undefined {
  return options.find((option) => credentialOptionMatches(option, reference));
}

/// The value a select uses for a credential: qualified by its vault, so two credentials
/// with one id in different vaults stay distinct options.
export function credentialOptionValue(reference: CredentialReference): string {
  return reference.vault ? `${reference.vault}/${reference.credentialId}` : reference.credentialId;
}

/// The select value showing `reference`: its option's value when the picker
/// offers it, otherwise its own (the editor then lists it as unlisted).
export function credentialSelectValue(
  options: readonly Pick<CredentialOption, "credentialId" | "vault">[],
  reference: CredentialReference,
): string {
  const option = matchingCredentialOption(options, reference);
  return credentialOptionValue(option ?? reference);
}

/// The reference a picked select value stands for. Picking an option takes
/// its vault; an option without one keeps the current vault only while the
/// credential id is unchanged. Picking the unlisted current reference keeps it.
/// Anything else picks nothing.
export function pickCredentialReference(
  options: readonly Pick<CredentialOption, "credentialId" | "vault">[],
  current: CredentialReference | null,
  value: string,
): CredentialReference | null {
  const option = options.find((candidate) => credentialOptionValue(candidate) === value);
  if (option) {
    const vault = option.vault ??
      (current && current.credentialId === option.credentialId ? current.vault ?? null : null);
    return { credentialId: option.credentialId, vault };
  }
  if (current?.credentialId && credentialSelectValue(options, current) === value) return current;
  return null;
}

/// The label of a referenced credential the picker does not offer. When the
/// offered credentials name their vaults and none is the reference's, the credential
/// lives in a vault the picker does not list rather than being gone.
export function unlistedCredentialLabel(
  options: readonly Pick<CredentialOption, "credentialId" | "vault">[],
  reference: CredentialReference,
): string {
  const otherVault = Boolean(reference.vault) &&
    options.length > 0 &&
    options.every((option) => option.vault && option.vault !== reference.vault);
  return `${reference.credentialId} (${otherVault ? "in another vault" : "unavailable"})`;
}

/// A reference as the wire takes it: the vault only when one is known.
export function credentialReferenceInput(reference: CredentialReference): { credentialId: string; vault?: string } {
  return reference.vault
    ? { credentialId: reference.credentialId, vault: reference.vault }
    : { credentialId: reference.credentialId };
}
