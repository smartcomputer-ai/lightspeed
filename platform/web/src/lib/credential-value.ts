import type { CredentialGrantOption, McpServer, SecretsInventory } from "@/api";

/// A token credential can be declared without its value (configuration as
/// code names it; a person sets the value later). It stays active and can be
/// referenced, but anything that uses it fails until the value is set.
export function credentialNeedsValue(
  grant: Pick<CredentialGrantOption, "providerKind" | "status" | "hasAccessToken">,
): boolean {
  return grant.providerKind === "staticToken" && grant.status === "active" && grant.hasAccessToken === false;
}

/// Appended to a credential's label wherever one is chosen from a list.
export const NO_VALUE_SUFFIX = " (no value yet)";

export function credentialValueSuffix(
  grant: Pick<CredentialGrantOption, "providerKind" | "status" | "hasAccessToken">,
): string {
  return credentialNeedsValue(grant) ? NO_VALUE_SUFFIX : "";
}

export function credentialName(grant: Pick<CredentialGrantOption, "grantId" | "displayName" | "subjectHint">): string {
  return grant.displayName || grant.subjectHint || grant.grantId;
}

/// The credentials among `grantIds` that have no value yet, once each, in
/// the order given. Ids with no matching credential are left out.
export function referencedCredentialsNeedingValue<T extends CredentialGrantOption>(
  grantIds: Iterable<string | null | undefined>,
  grants: readonly T[],
): T[] {
  const seen = new Set<string>();
  const result: T[] = [];
  for (const grantId of grantIds) {
    if (!grantId || seen.has(grantId)) continue;
    seen.add(grantId);
    const grant = grants.find((candidate) => candidate.grantId === grantId);
    if (grant && credentialNeedsValue(grant)) result.push(grant);
  }
  return result;
}

/// Every credential an MCP server sends: its bearer credential and the
/// credentials in its request headers.
export function mcpServerCredentialIds(server: Pick<McpServer, "credential" | "headers">): string[] {
  const ids = server.credential?.grantId ? [server.credential.grantId] : [];
  for (const header of Object.values(server.headers ?? {})) {
    if (header.type === "credential") ids.push(header.grantId);
  }
  return ids;
}

/// What sends a credential, as short phrases for one line: "MCP server crm",
/// "model provider anthropic". Environment bindings are read per environment
/// and are not included.
export function credentialUsers(
  grantId: string,
  mcpServers: readonly McpServer[],
  secrets: SecretsInventory | undefined,
): string[] {
  const users: string[] = [];
  for (const server of mcpServers) {
    if (mcpServerCredentialIds(server).includes(grantId)) {
      users.push(`MCP server ${server.displayName?.trim() || server.serverId}`);
    }
  }
  for (const provider of secrets?.providers ?? []) {
    const endpoint = provider.config.type === "githubApp" ? undefined : provider.config.endpoint;
    const headers = endpoint?.headers ?? {};
    if (Object.values(headers).some((header) => header.type === "credential" && header.grantId === grantId)) {
      users.push(`model provider ${provider.displayName ?? provider.providerId}`);
    }
  }
  return users;
}
