import type { CredentialOption, McpServer, SecretsInventory } from "@/api";

/// A token credential can be declared without its value (configuration as
/// code names it; a person sets the value later). It stays active and can be
/// referenced, but anything that uses it fails until the value is set.
export function credentialNeedsValue(
  credential: Pick<CredentialOption, "providerKind" | "status" | "hasSecret">,
): boolean {
  return credential.providerKind === "staticToken" && credential.status === "active" && credential.hasSecret === false;
}

/// Appended to a credential's label wherever one is chosen from a list.
export const NO_VALUE_SUFFIX = " (no value yet)";

export function credentialValueSuffix(
  credential: Pick<CredentialOption, "providerKind" | "status" | "hasSecret">,
): string {
  return credentialNeedsValue(credential) ? NO_VALUE_SUFFIX : "";
}

export function credentialName(credential: Pick<CredentialOption, "credentialId" | "displayName" | "subjectHint">): string {
  return credential.displayName || credential.subjectHint || credential.credentialId;
}

/// The credentials among `credentialIds` that have no value yet, once each, in
/// the order given. Ids with no matching credential are left out.
export function referencedCredentialsNeedingValue<T extends CredentialOption>(
  credentialIds: Iterable<string | null | undefined>,
  credentials: readonly T[],
): T[] {
  const seen = new Set<string>();
  const result: T[] = [];
  for (const credentialId of credentialIds) {
    if (!credentialId || seen.has(credentialId)) continue;
    seen.add(credentialId);
    const credential = credentials.find((candidate) => candidate.credentialId === credentialId);
    if (credential && credentialNeedsValue(credential)) result.push(credential);
  }
  return result;
}

/// Every credential an MCP server sends: its bearer credential and the
/// credentials in its request headers.
export function mcpServerCredentialIds(server: Pick<McpServer, "credential" | "headers">): string[] {
  const ids = server.credential?.credentialId ? [server.credential.credentialId] : [];
  for (const header of Object.values(server.headers ?? {})) {
    if (header.type === "credential") ids.push(header.credentialId);
  }
  return ids;
}

/// What sends a credential, as short phrases for one line: "MCP server crm",
/// "model provider anthropic". Environment bindings are read per environment
/// and are not included.
export function credentialUsers(
  credentialId: string,
  mcpServers: readonly McpServer[],
  secrets: SecretsInventory | undefined,
): string[] {
  const users: string[] = [];
  for (const server of mcpServers) {
    if (mcpServerCredentialIds(server).includes(credentialId)) {
      users.push(`MCP server ${server.displayName?.trim() || server.serverId}`);
    }
  }
  for (const provider of secrets?.providers ?? []) {
    const endpoint = provider.config.type === "githubApp" ? undefined : provider.config.endpoint;
    const headers = endpoint?.headers ?? {};
    if (Object.values(headers).some((header) => header.type === "credential" && header.credentialId === credentialId)) {
      users.push(`model provider ${provider.displayName ?? provider.providerId}`);
    }
  }
  return users;
}
