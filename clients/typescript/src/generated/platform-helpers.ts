/* Generated from platform/shared/contract by scripts/generate-platform.mjs. Do not edit. */
import type { CallOptions } from "../client.js";
import type { PlatformOperationId, PlatformOperationParams, PlatformOperationResult } from "./platform.js";
interface PlatformCaller { call<K extends PlatformOperationId>(operation: K, params: PlatformOperationParams<K>, options?: CallOptions): Promise<PlatformOperationResult<K>>; }
export const PLATFORM_CLIENT_HELPERS = {
  "readCurrentSession": "platform/session/read",
  "revokeCurrentSession": "platform/session/revoke",
  "listPersonalApiKeys": "platform/credentials/list",
  "createPersonalApiKey": "platform/credentials/create",
  "replacePersonalApiKey": "platform/credentials/replace",
  "revokePersonalApiKey": "platform/credentials/revoke",
  "listOrganizationApiKeys": "platform/organizations/credentials/list",
  "listServiceUserApiKeys": "platform/service-users/credentials/list",
  "createServiceUserApiKey": "platform/service-users/credentials/create",
  "replaceServiceUserApiKey": "platform/service-users/credentials/replace",
  "putServiceUserApiKey": "platform/service-users/credentials/put",
  "revokeServiceUserApiKey": "platform/service-users/credentials/revoke",
  "putOrganizationApp": "platform/organizations/apps/put",
  "listOrganizationApps": "platform/organizations/apps/list",
  "createOrganizationApp": "platform/organizations/apps/create",
  "readOrganizationApp": "platform/organizations/apps/read",
  "updateOrganizationApp": "platform/organizations/apps/update",
  "rotateOrganizationAppSecret": "platform/organizations/apps/rotate-secret",
  "deleteOrganizationApp": "platform/organizations/apps/delete",
  "listPlatformUsers": "platform/users/list",
  "getPlatformUser": "platform/users/get",
  "putPlatformUser": "platform/users/put",
  "resetPlatformUserIdentity": "platform/users/reset-identity",
  "suspendPlatformUser": "platform/users/suspend",
  "restorePlatformUser": "platform/users/restore",
  "listPlatformSettings": "platform/settings/list",
  "putPlatformSetting": "platform/settings/put",
  "listOrganizations": "platform/organizations/list",
  "enrollOrganization": "platform/organizations/enroll",
  "createOrganization": "platform/organizations/create",
  "ensurePersonalOrganization": "platform/organizations/ensure-personal",
  "readOrganization": "platform/organizations/read",
  "updateOrganization": "platform/organizations/update",
  "listOrganizationMembers": "platform/organizations/members/list",
  "putOrganizationMember": "platform/organizations/members/put",
  "removeOrganizationMember": "platform/organizations/members/delete",
  "listServiceUsers": "platform/organizations/service-users/list",
  "createServiceUser": "platform/organizations/service-users/create",
  "updateServiceUser": "platform/organizations/service-users/update",
  "listFederatedCredentials": "platform/service-users/federated-credentials/list",
  "putFederatedCredential": "platform/service-users/federated-credentials/put",
  "deleteFederatedCredential": "platform/service-users/federated-credentials/delete",
  "adoptUniverse": "platform/universes/adopt",
  "createUniverse": "platform/universes/create",
  "updateUniverse": "platform/universes/update",
  "listUniverseGrants": "platform/universes/grants/list",
  "putUniverseGrant": "platform/universes/grants/put",
  "removeUniverseGrant": "platform/universes/grants/delete",
  "readPlatformUniverse": "platform/universes/read",
  "readUniverseAccessPolicy": "platform/universes/access-policy/read",
  "putUniverseAccessPolicy": "platform/universes/access-policy/put",
  "listEnvironmentProviderRules": "platform/environment-providers/rules/list",
  "readEnvironmentProviderRules": "platform/environment-providers/rules/read",
  "putEnvironmentProviderRules": "platform/environment-providers/rules/put",
  "readUniverseEnvironmentProviderChoices": "platform/universes/environment-providers/read",
  "putUniverseEnvironmentProviderChoices": "platform/universes/environment-providers/put",
  "listVaultRules": "platform/vaults/rules/list",
  "readVaultRules": "platform/vaults/rules/read",
  "putVaultRules": "platform/vaults/rules/put",
  "readUniverseVaultChoices": "platform/universes/vaults/read",
  "putUniverseVaultChoices": "platform/universes/vaults/put",
  "listTemplates": "platform/templates/list",
  "readTemplate": "platform/templates/read",
  "putTemplate": "platform/templates/put",
  "deleteTemplate": "platform/templates/delete",
  "applyTemplate": "platform/templates/apply",
  "readUniverseTemplates": "platform/universes/templates/read",
  "putUniverseTemplates": "platform/universes/templates/put",
  "applyUniverseTemplates": "platform/universes/templates/apply",
  "readUniverseDocument": "platform/universes/document/read",
  "putUniverseDocument": "platform/universes/document/put",
  "deleteUniverseDocument": "platform/universes/document/delete"
} as const;
export class PlatformHelpers {
  constructor(private readonly client: PlatformCaller) {}
  readCurrentSession(params: PlatformOperationParams<"platform/session/read"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/session/read">> {
    return this.client.call("platform/session/read", params, options);
  }
  revokeCurrentSession(params: PlatformOperationParams<"platform/session/revoke"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/session/revoke">> {
    return this.client.call("platform/session/revoke", params, options);
  }
  listPersonalApiKeys(params: PlatformOperationParams<"platform/credentials/list"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/credentials/list">> {
    return this.client.call("platform/credentials/list", params, options);
  }
  createPersonalApiKey(params: PlatformOperationParams<"platform/credentials/create">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/credentials/create">> {
    return this.client.call("platform/credentials/create", params, options);
  }
  replacePersonalApiKey(params: PlatformOperationParams<"platform/credentials/replace">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/credentials/replace">> {
    return this.client.call("platform/credentials/replace", params, options);
  }
  revokePersonalApiKey(params: PlatformOperationParams<"platform/credentials/revoke">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/credentials/revoke">> {
    return this.client.call("platform/credentials/revoke", params, options);
  }
  listOrganizationApiKeys(params: PlatformOperationParams<"platform/organizations/credentials/list">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/credentials/list">> {
    return this.client.call("platform/organizations/credentials/list", params, options);
  }
  listServiceUserApiKeys(params: PlatformOperationParams<"platform/service-users/credentials/list">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/service-users/credentials/list">> {
    return this.client.call("platform/service-users/credentials/list", params, options);
  }
  createServiceUserApiKey(params: PlatformOperationParams<"platform/service-users/credentials/create">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/service-users/credentials/create">> {
    return this.client.call("platform/service-users/credentials/create", params, options);
  }
  replaceServiceUserApiKey(params: PlatformOperationParams<"platform/service-users/credentials/replace">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/service-users/credentials/replace">> {
    return this.client.call("platform/service-users/credentials/replace", params, options);
  }
  putServiceUserApiKey(params: PlatformOperationParams<"platform/service-users/credentials/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/service-users/credentials/put">> {
    return this.client.call("platform/service-users/credentials/put", params, options);
  }
  revokeServiceUserApiKey(params: PlatformOperationParams<"platform/service-users/credentials/revoke">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/service-users/credentials/revoke">> {
    return this.client.call("platform/service-users/credentials/revoke", params, options);
  }
  putOrganizationApp(params: PlatformOperationParams<"platform/organizations/apps/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/apps/put">> {
    return this.client.call("platform/organizations/apps/put", params, options);
  }
  listOrganizationApps(params: PlatformOperationParams<"platform/organizations/apps/list">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/apps/list">> {
    return this.client.call("platform/organizations/apps/list", params, options);
  }
  createOrganizationApp(params: PlatformOperationParams<"platform/organizations/apps/create">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/apps/create">> {
    return this.client.call("platform/organizations/apps/create", params, options);
  }
  readOrganizationApp(params: PlatformOperationParams<"platform/organizations/apps/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/apps/read">> {
    return this.client.call("platform/organizations/apps/read", params, options);
  }
  updateOrganizationApp(params: PlatformOperationParams<"platform/organizations/apps/update">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/apps/update">> {
    return this.client.call("platform/organizations/apps/update", params, options);
  }
  rotateOrganizationAppSecret(params: PlatformOperationParams<"platform/organizations/apps/rotate-secret">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/apps/rotate-secret">> {
    return this.client.call("platform/organizations/apps/rotate-secret", params, options);
  }
  deleteOrganizationApp(params: PlatformOperationParams<"platform/organizations/apps/delete">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/apps/delete">> {
    return this.client.call("platform/organizations/apps/delete", params, options);
  }
  listPlatformUsers(params: PlatformOperationParams<"platform/users/list"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/users/list">> {
    return this.client.call("platform/users/list", params, options);
  }
  getPlatformUser(params: PlatformOperationParams<"platform/users/get"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/users/get">> {
    return this.client.call("platform/users/get", params, options);
  }
  putPlatformUser(params: PlatformOperationParams<"platform/users/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/users/put">> {
    return this.client.call("platform/users/put", params, options);
  }
  resetPlatformUserIdentity(params: PlatformOperationParams<"platform/users/reset-identity">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/users/reset-identity">> {
    return this.client.call("platform/users/reset-identity", params, options);
  }
  suspendPlatformUser(params: PlatformOperationParams<"platform/users/suspend">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/users/suspend">> {
    return this.client.call("platform/users/suspend", params, options);
  }
  restorePlatformUser(params: PlatformOperationParams<"platform/users/restore">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/users/restore">> {
    return this.client.call("platform/users/restore", params, options);
  }
  listPlatformSettings(params: PlatformOperationParams<"platform/settings/list"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/settings/list">> {
    return this.client.call("platform/settings/list", params, options);
  }
  putPlatformSetting(params: PlatformOperationParams<"platform/settings/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/settings/put">> {
    return this.client.call("platform/settings/put", params, options);
  }
  listOrganizations(params: PlatformOperationParams<"platform/organizations/list"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/list">> {
    return this.client.call("platform/organizations/list", params, options);
  }
  enrollOrganization(params: PlatformOperationParams<"platform/organizations/enroll">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/enroll">> {
    return this.client.call("platform/organizations/enroll", params, options);
  }
  createOrganization(params: PlatformOperationParams<"platform/organizations/create">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/create">> {
    return this.client.call("platform/organizations/create", params, options);
  }
  ensurePersonalOrganization(params: PlatformOperationParams<"platform/organizations/ensure-personal">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/ensure-personal">> {
    return this.client.call("platform/organizations/ensure-personal", params, options);
  }
  readOrganization(params: PlatformOperationParams<"platform/organizations/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/read">> {
    return this.client.call("platform/organizations/read", params, options);
  }
  updateOrganization(params: PlatformOperationParams<"platform/organizations/update">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/update">> {
    return this.client.call("platform/organizations/update", params, options);
  }
  listOrganizationMembers(params: PlatformOperationParams<"platform/organizations/members/list">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/members/list">> {
    return this.client.call("platform/organizations/members/list", params, options);
  }
  putOrganizationMember(params: PlatformOperationParams<"platform/organizations/members/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/members/put">> {
    return this.client.call("platform/organizations/members/put", params, options);
  }
  removeOrganizationMember(params: PlatformOperationParams<"platform/organizations/members/delete">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/members/delete">> {
    return this.client.call("platform/organizations/members/delete", params, options);
  }
  listServiceUsers(params: PlatformOperationParams<"platform/organizations/service-users/list">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/service-users/list">> {
    return this.client.call("platform/organizations/service-users/list", params, options);
  }
  createServiceUser(params: PlatformOperationParams<"platform/organizations/service-users/create">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/service-users/create">> {
    return this.client.call("platform/organizations/service-users/create", params, options);
  }
  updateServiceUser(params: PlatformOperationParams<"platform/organizations/service-users/update">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/organizations/service-users/update">> {
    return this.client.call("platform/organizations/service-users/update", params, options);
  }
  listFederatedCredentials(params: PlatformOperationParams<"platform/service-users/federated-credentials/list">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/service-users/federated-credentials/list">> {
    return this.client.call("platform/service-users/federated-credentials/list", params, options);
  }
  putFederatedCredential(params: PlatformOperationParams<"platform/service-users/federated-credentials/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/service-users/federated-credentials/put">> {
    return this.client.call("platform/service-users/federated-credentials/put", params, options);
  }
  deleteFederatedCredential(params: PlatformOperationParams<"platform/service-users/federated-credentials/delete">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/service-users/federated-credentials/delete">> {
    return this.client.call("platform/service-users/federated-credentials/delete", params, options);
  }
  adoptUniverse(params: PlatformOperationParams<"platform/universes/adopt">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/adopt">> {
    return this.client.call("platform/universes/adopt", params, options);
  }
  createUniverse(params: PlatformOperationParams<"platform/universes/create">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/create">> {
    return this.client.call("platform/universes/create", params, options);
  }
  updateUniverse(params: PlatformOperationParams<"platform/universes/update">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/update">> {
    return this.client.call("platform/universes/update", params, options);
  }
  listUniverseGrants(params: PlatformOperationParams<"platform/universes/grants/list">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/grants/list">> {
    return this.client.call("platform/universes/grants/list", params, options);
  }
  putUniverseGrant(params: PlatformOperationParams<"platform/universes/grants/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/grants/put">> {
    return this.client.call("platform/universes/grants/put", params, options);
  }
  removeUniverseGrant(params: PlatformOperationParams<"platform/universes/grants/delete">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/grants/delete">> {
    return this.client.call("platform/universes/grants/delete", params, options);
  }
  readPlatformUniverse(params: PlatformOperationParams<"platform/universes/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/read">> {
    return this.client.call("platform/universes/read", params, options);
  }
  readUniverseAccessPolicy(params: PlatformOperationParams<"platform/universes/access-policy/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/access-policy/read">> {
    return this.client.call("platform/universes/access-policy/read", params, options);
  }
  putUniverseAccessPolicy(params: PlatformOperationParams<"platform/universes/access-policy/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/access-policy/put">> {
    return this.client.call("platform/universes/access-policy/put", params, options);
  }
  listEnvironmentProviderRules(params: PlatformOperationParams<"platform/environment-providers/rules/list"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/environment-providers/rules/list">> {
    return this.client.call("platform/environment-providers/rules/list", params, options);
  }
  readEnvironmentProviderRules(params: PlatformOperationParams<"platform/environment-providers/rules/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/environment-providers/rules/read">> {
    return this.client.call("platform/environment-providers/rules/read", params, options);
  }
  putEnvironmentProviderRules(params: PlatformOperationParams<"platform/environment-providers/rules/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/environment-providers/rules/put">> {
    return this.client.call("platform/environment-providers/rules/put", params, options);
  }
  readUniverseEnvironmentProviderChoices(params: PlatformOperationParams<"platform/universes/environment-providers/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/environment-providers/read">> {
    return this.client.call("platform/universes/environment-providers/read", params, options);
  }
  putUniverseEnvironmentProviderChoices(params: PlatformOperationParams<"platform/universes/environment-providers/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/environment-providers/put">> {
    return this.client.call("platform/universes/environment-providers/put", params, options);
  }
  listVaultRules(params: PlatformOperationParams<"platform/vaults/rules/list"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/vaults/rules/list">> {
    return this.client.call("platform/vaults/rules/list", params, options);
  }
  readVaultRules(params: PlatformOperationParams<"platform/vaults/rules/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/vaults/rules/read">> {
    return this.client.call("platform/vaults/rules/read", params, options);
  }
  putVaultRules(params: PlatformOperationParams<"platform/vaults/rules/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/vaults/rules/put">> {
    return this.client.call("platform/vaults/rules/put", params, options);
  }
  readUniverseVaultChoices(params: PlatformOperationParams<"platform/universes/vaults/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/vaults/read">> {
    return this.client.call("platform/universes/vaults/read", params, options);
  }
  putUniverseVaultChoices(params: PlatformOperationParams<"platform/universes/vaults/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/vaults/put">> {
    return this.client.call("platform/universes/vaults/put", params, options);
  }
  listTemplates(params: PlatformOperationParams<"platform/templates/list"> = {}, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/templates/list">> {
    return this.client.call("platform/templates/list", params, options);
  }
  readTemplate(params: PlatformOperationParams<"platform/templates/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/templates/read">> {
    return this.client.call("platform/templates/read", params, options);
  }
  putTemplate(params: PlatformOperationParams<"platform/templates/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/templates/put">> {
    return this.client.call("platform/templates/put", params, options);
  }
  deleteTemplate(params: PlatformOperationParams<"platform/templates/delete">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/templates/delete">> {
    return this.client.call("platform/templates/delete", params, options);
  }
  applyTemplate(params: PlatformOperationParams<"platform/templates/apply">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/templates/apply">> {
    return this.client.call("platform/templates/apply", params, options);
  }
  readUniverseTemplates(params: PlatformOperationParams<"platform/universes/templates/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/templates/read">> {
    return this.client.call("platform/universes/templates/read", params, options);
  }
  putUniverseTemplates(params: PlatformOperationParams<"platform/universes/templates/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/templates/put">> {
    return this.client.call("platform/universes/templates/put", params, options);
  }
  applyUniverseTemplates(params: PlatformOperationParams<"platform/universes/templates/apply">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/templates/apply">> {
    return this.client.call("platform/universes/templates/apply", params, options);
  }
  readUniverseDocument(params: PlatformOperationParams<"platform/universes/document/read">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/document/read">> {
    return this.client.call("platform/universes/document/read", params, options);
  }
  putUniverseDocument(params: PlatformOperationParams<"platform/universes/document/put">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/document/put">> {
    return this.client.call("platform/universes/document/put", params, options);
  }
  deleteUniverseDocument(params: PlatformOperationParams<"platform/universes/document/delete">, options: CallOptions = {}): Promise<PlatformOperationResult<"platform/universes/document/delete">> {
    return this.client.call("platform/universes/document/delete", params, options);
  }
}
