/// Where a credential or model provider form reads and writes: a universe's
/// own vault, for the universe's Operators, or a shared vault, which only a
/// Platform Admin manages. The forms are the same; the routes and a few
/// rules differ.
import { api, type ModelEndpointConfig, type SecretCredential, type SecretProvider } from "@/api";

export type CredentialStore =
  | { kind: "universe"; universeId: string }
  | { kind: "vault"; vaultId: string };

export function universeStore(universeId: string): CredentialStore {
  return { kind: "universe", universeId };
}

export function vaultStore(vaultId: string): CredentialStore {
  return { kind: "vault", vaultId };
}

const universePath = (universeId: string) => `/api/ui/universes/${universeId}`;
const vaultPath = (vaultId: string) => `/api/ui/admin/vaults/${encodeURIComponent(vaultId)}`;

export interface ModelProviderInput {
  provider: string;
  /// The API key. Absent keeps the key a provider already has.
  secret?: string;
  endpoint?: Omit<ModelEndpointConfig, "apiKinds"> & { apiKinds: readonly ModelEndpointConfig["apiKinds"][number][] };
  displayName?: string;
  replace: boolean;
  /// Shared vaults only: whether environments may be given the key.
  bindable?: boolean;
}

export function saveModelProvider(store: CredentialStore, input: ModelProviderInput): Promise<SecretProvider> {
  if (store.kind === "universe") {
    const { bindable: _bindable, ...body } = input;
    return api<SecretProvider>("POST", `${universePath(store.universeId)}/integrations/model-keys`, body);
  }
  const { provider, ...body } = input;
  return api<SecretProvider>("PUT", `${vaultPath(store.vaultId)}/providers/${encodeURIComponent(provider)}`, body);
}

export function removeModelProvider(store: CredentialStore, providerRowId: string): Promise<SecretProvider> {
  const id = encodeURIComponent(providerRowId);
  return api<SecretProvider>("DELETE", store.kind === "universe"
    ? `${universePath(store.universeId)}/secrets/providers/${id}`
    : `${vaultPath(store.vaultId)}/providers/${id}`);
}

/// The token credentials of the store: created by POST, with
/// `/<id>/replace` to set a secret and DELETE `/<id>` to revoke.
export function tokenCredentialsPath(store: CredentialStore): string {
  return store.kind === "universe"
    ? `${universePath(store.universeId)}/secrets/credentials`
    : `${vaultPath(store.vaultId)}/credentials`;
}

export function replaceCredentialValue(store: CredentialStore, credentialId: string, secret: string): Promise<SecretCredential> {
  return api<SecretCredential>("POST", `${tokenCredentialsPath(store)}/${encodeURIComponent(credentialId)}/replace`, { secret });
}

export function revokeCredential(store: CredentialStore, credentialId: string): Promise<SecretCredential> {
  return api<SecretCredential>("DELETE", `${tokenCredentialsPath(store)}/${encodeURIComponent(credentialId)}`);
}

/// The credentials a header of one of the store's model providers may name:
/// only those beside the provider. A model provider's headers cannot name
/// another vault, so a universe is asked for its own credentials alone.
export function headerCredentialsRequest(store: CredentialStore): { queryKey: unknown[]; path: string } {
  return store.kind === "universe"
    ? { queryKey: ["credentials", store.universeId, "own"], path: `${universePath(store.universeId)}/credentials?scope=own` }
    : { queryKey: ["vault-credentials", store.vaultId], path: `${vaultPath(store.vaultId)}/credentials` };
}
