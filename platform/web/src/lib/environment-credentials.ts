import { useQuery } from "@tanstack/react-query";
import {
  api,
  type EnvironmentCredentialSource,
  type SecretCredential,
  type SecretProvider,
  type SecretsInventory,
  type UniverseVault,
} from "@/api";
import { credentialNeedsValue, credentialValueSuffix } from "@/lib/credential-value";
import { sharedSuffix, sharedVaultName } from "@/lib/vaults";

/// Shared helpers for choosing an environment credential source from the
/// universe secrets inventory (Environments → Assign credential, and profile
/// provision credentials). Option values are stable strings so `<Select>`
/// can round-trip them. A source in a shared vault names that vault; one in
/// the universe's own vault names none.

export interface EnvironmentCredentialOption {
  value: string;
  label: string;
}

/// A process in the environment receives the plain value, so only a
/// credential created as retrievable can be bound. The runtime refuses the
/// rest; the picker leaves them out and says so.
export function isBindableCredential(credential: Pick<SecretCredential, "status" | "exposure">): boolean {
  return credential.status === "active" && credential.exposure === "retrievable";
}

/// Why brokered credentials are missing from the picker, or null when none
/// are: their value stays inside Lightspeed and cannot be handed to a machine.
export function brokeredCredentialNote(secrets: SecretsInventory | undefined): string | null {
  const count = (secrets?.credentials ?? []).filter(
    (credential) => credential.status === "active" && credential.exposure !== "retrievable",
  ).length;
  if (count === 0) return null;
  const subject = count === 1 ? "1 credential is" : `${count} credentials are`;
  return `${subject} not listed: only credentials created as retrievable can be assigned, because the process receives the plain value. Exposure is fixed at creation, so add a new retrievable credential to use one here.`;
}

/// Of a provider's stored credentials, only a model API key may be bound,
/// and only where the provider allows it: a universe's own does unless told
/// otherwise, a shared vault's only when its admin turned it on.
function isBindableProvider(provider: SecretProvider): boolean {
  return provider.status === "active"
    && provider.hasSecret
    && provider.config.type === "modelApiKey"
    && provider.bindable !== false;
}

function credentialLabel(credential: SecretCredential): string {
  return (credential.providerId === "environment-secret"
    ? `${accessCredentialName(credential)} · Environment secret`
    : `${accessCredentialName(credential)} · Access credential`) + credentialValueSuffix(credential);
}

const SHARED_CREDENTIAL = "shared-credential:";
const SHARED_PROVIDER = "shared-provider:";

/// `<vault id>:<id>` after a shared prefix. A vault id is a UUID and holds no
/// colon; a provider's credential id does.
function sharedReference(value: string, prefix: string): { vault: string; id: string } {
  const rest = value.slice(prefix.length);
  const separator = rest.indexOf(":");
  if (separator <= 0 || separator === rest.length - 1) throw new Error("invalid environment credential source");
  return { vault: rest.slice(0, separator), id: rest.slice(separator + 1) };
}

/// The shared-vault entry a stored source names, when it names one.
function sharedSource(source: EnvironmentCredentialSource, secrets: SecretsInventory | undefined) {
  return source.type === "credential" ? sharedCredential(source, secrets) : sharedProvider(source, secrets);
}

function sharedCredential(
  source: Extract<EnvironmentCredentialSource, { type: "credential" }>,
  secrets: SecretsInventory | undefined,
): SecretCredential | undefined {
  if (!source.vault) return undefined;
  return secrets?.shared?.credentials.find((credential) => credential.vault === source.vault && credential.credentialId === source.credentialId);
}

function sharedProvider(
  source: Extract<EnvironmentCredentialSource, { type: "providerKey" }>,
  secrets: SecretsInventory | undefined,
): SecretProvider | undefined {
  if (!source.vault) return undefined;
  return secrets?.shared?.providers.find((provider) => provider.vault === source.vault && provider.providerRowId === source.providerId);
}

/// The universe's own sources, then those of the shared vaults it uses:
/// retrievable credentials, and model provider keys their vault lets
/// environments have. `vaults` names the shared vaults in the labels.
export function environmentCredentialOptions(
  secrets: SecretsInventory | undefined,
  vaults?: readonly UniverseVault[],
): EnvironmentCredentialOption[] {
  if (!secrets) return [];
  const from = (vault: string | undefined) => sharedSuffix(sharedVaultName(vaults, vault) ?? "a shared vault");
  return [
    ...secrets.credentials
      .filter(isBindableCredential)
      .map((credential) => ({
        value: `credential:${credential.credentialId}`,
        label: credentialLabel(credential),
      })),
    ...secrets.providers
      .filter(isBindableProvider)
      .map((provider) => ({
        value: `provider:${provider.providerRowId}`,
        label: `${modelProviderName(provider)} · Model provider API key`,
      })),
    ...(secrets.shared?.credentials ?? [])
      .filter((credential) => credential.vault && isBindableCredential(credential))
      .map((credential) => ({
        value: `${SHARED_CREDENTIAL}${credential.vault}:${credential.credentialId}`,
        label: credentialLabel(credential) + from(credential.vault),
      })),
    ...(secrets.shared?.providers ?? [])
      .filter((provider) => provider.vault && provider.bindable === true && isBindableProvider(provider))
      .map((provider) => ({
        value: `${SHARED_PROVIDER}${provider.vault}:${provider.providerRowId}`,
        label: `${modelProviderName(provider)} · Model provider API key${from(provider.vault)}`,
      })),
  ];
}

export function environmentCredentialSourceFromValue(value: string): EnvironmentCredentialSource {
  if (value.startsWith("credential:")) {
    return { type: "credential", credentialId: value.slice("credential:".length) };
  }
  if (value.startsWith("provider:")) {
    return { type: "providerKey", providerId: value.slice("provider:".length) };
  }
  if (value.startsWith(SHARED_CREDENTIAL)) {
    const { vault, id } = sharedReference(value, SHARED_CREDENTIAL);
    return { type: "credential", credentialId: id, vault };
  }
  if (value.startsWith(SHARED_PROVIDER)) {
    const { vault, id } = sharedReference(value, SHARED_PROVIDER);
    return { type: "providerKey", providerId: id, vault };
  }
  throw new Error("invalid environment credential source");
}

/// Inverse of `environmentCredentialSourceFromValue` for editing saved
/// sources. `secrets` tells a source in a shared vault from one in the
/// universe's own, whose vault reads return as well.
export function environmentCredentialSourceValue(
  source: EnvironmentCredentialSource,
  secrets?: SecretsInventory,
): string {
  const shared = sharedSource(source, secrets) !== undefined;
  if (source.type === "credential") return shared ? `${SHARED_CREDENTIAL}${source.vault}:${source.credentialId}` : `credential:${source.credentialId}`;
  return shared ? `${SHARED_PROVIDER}${source.vault}:${source.providerId}` : `provider:${source.providerId}`;
}

/// The shared vault a stored source is in, by name, or null for the
/// universe's own vault.
export function environmentCredentialSourceVault(
  source: EnvironmentCredentialSource,
  secrets: SecretsInventory | undefined,
  vaults: readonly UniverseVault[] | undefined,
): string | null {
  const name = sharedVaultName(vaults, source.vault);
  if (name) return name;
  return sharedSource(source, secrets) ? "a shared vault" : null;
}

export function environmentCredentialSourceLabel(
  source: EnvironmentCredentialSource,
  secrets: SecretsInventory | undefined,
): string {
  if (source.type === "credential") {
    const shared = sharedCredential(source, secrets);
    if (shared) return accessCredentialName(shared);
    const credential = secrets?.credentials.find((candidate) => candidate.credentialId === source.credentialId);
    return credential ? accessCredentialName(credential) : source.credentialId;
  }
  const shared = sharedProvider(source, secrets);
  if (shared) return modelProviderName(shared);
  const provider = secrets?.providers.find(
    (candidate) => candidate.providerRowId === source.providerId,
  );
  return provider ? modelProviderName(provider) : source.providerId;
}

export function environmentCredentialAvailable(
  source: EnvironmentCredentialSource,
  secrets: SecretsInventory | undefined,
): boolean {
  if (!secrets) return true;
  if (source.type === "credential") {
    const shared = sharedCredential(source, secrets);
    if (shared) return isBindableCredential(shared);
    return secrets.credentials.some(
      (credential) => credential.credentialId === source.credentialId && isBindableCredential(credential),
    );
  }
  const shared = sharedProvider(source, secrets);
  if (shared) return isBindableProvider(shared) && shared.bindable === true;
  return secrets.providers.some(
    (provider) => provider.providerRowId === source.providerId && isBindableProvider(provider),
  );
}

/// The assigned access credential that has no value yet, if this source is one.
export function environmentCredentialNeedingValue(
  source: EnvironmentCredentialSource,
  secrets: SecretsInventory | undefined,
): SecretCredential | undefined {
  if (source.type !== "credential") return undefined;
  const credential = sharedCredential(source, secrets)
    ?? secrets?.credentials.find((candidate) => candidate.credentialId === source.credentialId);
  return credential && credentialNeedsValue(credential) ? credential : undefined;
}

export function accessCredentialName(credential: SecretCredential): string {
  return credential.displayName ?? credential.subjectHint ?? credential.credentialId;
}

export function modelProviderName(provider: SecretProvider): string {
  return provider.displayName ?? provider.providerId;
}


/// The universe secrets inventory (shared query key with the Models and
/// Credentials pages).
export function useSecretsInventory(universeId: string, enabled = true) {
  return useQuery({
    queryKey: ["secrets", universeId],
    queryFn: () => api<SecretsInventory>("GET", `/api/ui/universes/${universeId}/secrets`),
    enabled,
  });
}
