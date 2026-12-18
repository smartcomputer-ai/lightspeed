/* Generated from platform/shared/contract by scripts/generate-platform.mjs. Do not edit. */
import type * as T from "./platform-types.js";
export interface PlatformOperationMap {
  "platform/session/read": { params: T.PlatformSessionReadParams; result: T.PlatformSessionReadResult };
  "platform/session/revoke": { params: T.PlatformSessionRevokeParams; result: T.PlatformSessionRevokeResult };
  "platform/credentials/list": { params: T.PlatformCredentialsListParams; result: T.PlatformCredentialsListResult };
  "platform/credentials/create": { params: T.PlatformCredentialsCreateParams; result: T.PlatformCredentialsCreateResult };
  "platform/credentials/replace": { params: T.PlatformCredentialsReplaceParams; result: T.PlatformCredentialsReplaceResult };
  "platform/credentials/revoke": { params: T.PlatformCredentialsRevokeParams; result: T.PlatformCredentialsRevokeResult };
  "platform/organizations/credentials/list": { params: T.PlatformOrganizationsCredentialsListParams; result: T.PlatformOrganizationsCredentialsListResult };
  "platform/service-users/credentials/list": { params: T.PlatformServiceUsersCredentialsListParams; result: T.PlatformServiceUsersCredentialsListResult };
  "platform/service-users/credentials/create": { params: T.PlatformServiceUsersCredentialsCreateParams; result: T.PlatformServiceUsersCredentialsCreateResult };
  "platform/service-users/credentials/replace": { params: T.PlatformServiceUsersCredentialsReplaceParams; result: T.PlatformServiceUsersCredentialsReplaceResult };
  "platform/service-users/credentials/put": { params: T.PlatformServiceUsersCredentialsPutParams; result: T.PlatformServiceUsersCredentialsPutResult };
  "platform/service-users/credentials/revoke": { params: T.PlatformServiceUsersCredentialsRevokeParams; result: T.PlatformServiceUsersCredentialsRevokeResult };
  "platform/organizations/apps/put": { params: T.PlatformOrganizationsAppsPutParams; result: T.PlatformOrganizationsAppsPutResult };
  "platform/organizations/apps/list": { params: T.PlatformOrganizationsAppsListParams; result: T.PlatformOrganizationsAppsListResult };
  "platform/organizations/apps/create": { params: T.PlatformOrganizationsAppsCreateParams; result: T.PlatformOrganizationsAppsCreateResult };
  "platform/organizations/apps/read": { params: T.PlatformOrganizationsAppsReadParams; result: T.PlatformOrganizationsAppsReadResult };
  "platform/organizations/apps/update": { params: T.PlatformOrganizationsAppsUpdateParams; result: T.PlatformOrganizationsAppsUpdateResult };
  "platform/organizations/apps/rotate-secret": { params: T.PlatformOrganizationsAppsRotateSecretParams; result: T.PlatformOrganizationsAppsRotateSecretResult };
  "platform/organizations/apps/delete": { params: T.PlatformOrganizationsAppsDeleteParams; result: T.PlatformOrganizationsAppsDeleteResult };
  "platform/users/list": { params: T.PlatformUsersListParams; result: T.PlatformUsersListResult };
  "platform/users/get": { params: T.PlatformUsersGetParams; result: T.PlatformUsersGetResult };
  "platform/users/put": { params: T.PlatformUsersPutParams; result: T.PlatformUsersPutResult };
  "platform/users/reset-identity": { params: T.PlatformUsersResetIdentityParams; result: T.PlatformUsersResetIdentityResult };
  "platform/users/suspend": { params: T.PlatformUsersSuspendParams; result: T.PlatformUsersSuspendResult };
  "platform/users/restore": { params: T.PlatformUsersRestoreParams; result: T.PlatformUsersRestoreResult };
  "platform/settings/list": { params: T.PlatformSettingsListParams; result: T.PlatformSettingsListResult };
  "platform/settings/put": { params: T.PlatformSettingsPutParams; result: T.PlatformSettingsPutResult };
  "platform/organizations/list": { params: T.PlatformOrganizationsListParams; result: T.PlatformOrganizationsListResult };
  "platform/organizations/enroll": { params: T.PlatformOrganizationsEnrollParams; result: T.PlatformOrganizationsEnrollResult };
  "platform/organizations/create": { params: T.PlatformOrganizationsCreateParams; result: T.PlatformOrganizationsCreateResult };
  "platform/organizations/ensure-personal": { params: T.PlatformOrganizationsEnsurePersonalParams; result: T.PlatformOrganizationsEnsurePersonalResult };
  "platform/organizations/read": { params: T.PlatformOrganizationsReadParams; result: T.PlatformOrganizationsReadResult };
  "platform/organizations/update": { params: T.PlatformOrganizationsUpdateParams; result: T.PlatformOrganizationsUpdateResult };
  "platform/organizations/members/list": { params: T.PlatformOrganizationsMembersListParams; result: T.PlatformOrganizationsMembersListResult };
  "platform/organizations/members/put": { params: T.PlatformOrganizationsMembersPutParams; result: T.PlatformOrganizationsMembersPutResult };
  "platform/organizations/members/delete": { params: T.PlatformOrganizationsMembersDeleteParams; result: T.PlatformOrganizationsMembersDeleteResult };
  "platform/organizations/service-users/list": { params: T.PlatformOrganizationsServiceUsersListParams; result: T.PlatformOrganizationsServiceUsersListResult };
  "platform/organizations/service-users/create": { params: T.PlatformOrganizationsServiceUsersCreateParams; result: T.PlatformOrganizationsServiceUsersCreateResult };
  "platform/organizations/service-users/update": { params: T.PlatformOrganizationsServiceUsersUpdateParams; result: T.PlatformOrganizationsServiceUsersUpdateResult };
  "platform/service-users/federated-credentials/list": { params: T.PlatformServiceUsersFederatedCredentialsListParams; result: T.PlatformServiceUsersFederatedCredentialsListResult };
  "platform/service-users/federated-credentials/put": { params: T.PlatformServiceUsersFederatedCredentialsPutParams; result: T.PlatformServiceUsersFederatedCredentialsPutResult };
  "platform/service-users/federated-credentials/delete": { params: T.PlatformServiceUsersFederatedCredentialsDeleteParams; result: T.PlatformServiceUsersFederatedCredentialsDeleteResult };
  "platform/universes/adopt": { params: T.PlatformUniversesAdoptParams; result: T.PlatformUniversesAdoptResult };
  "platform/universes/create": { params: T.PlatformUniversesCreateParams; result: T.PlatformUniversesCreateResult };
  "platform/universes/update": { params: T.PlatformUniversesUpdateParams; result: T.PlatformUniversesUpdateResult };
  "platform/universes/grants/list": { params: T.PlatformUniversesGrantsListParams; result: T.PlatformUniversesGrantsListResult };
  "platform/universes/grants/put": { params: T.PlatformUniversesGrantsPutParams; result: T.PlatformUniversesGrantsPutResult };
  "platform/universes/grants/delete": { params: T.PlatformUniversesGrantsDeleteParams; result: T.PlatformUniversesGrantsDeleteResult };
  "platform/universes/read": { params: T.PlatformUniversesReadParams; result: T.PlatformUniversesReadResult };
  "platform/universes/access-policy/read": { params: T.PlatformUniversesAccessPolicyReadParams; result: T.PlatformUniversesAccessPolicyReadResult };
  "platform/universes/access-policy/put": { params: T.PlatformUniversesAccessPolicyPutParams; result: T.PlatformUniversesAccessPolicyPutResult };
  "platform/environment-providers/rules/list": { params: T.PlatformEnvironmentProvidersRulesListParams; result: T.PlatformEnvironmentProvidersRulesListResult };
  "platform/environment-providers/rules/read": { params: T.PlatformEnvironmentProvidersRulesReadParams; result: T.PlatformEnvironmentProvidersRulesReadResult };
  "platform/environment-providers/rules/put": { params: T.PlatformEnvironmentProvidersRulesPutParams; result: T.PlatformEnvironmentProvidersRulesPutResult };
  "platform/universes/environment-providers/read": { params: T.PlatformUniversesEnvironmentProvidersReadParams; result: T.PlatformUniversesEnvironmentProvidersReadResult };
  "platform/universes/environment-providers/put": { params: T.PlatformUniversesEnvironmentProvidersPutParams; result: T.PlatformUniversesEnvironmentProvidersPutResult };
  "platform/vaults/rules/list": { params: T.PlatformVaultsRulesListParams; result: T.PlatformVaultsRulesListResult };
  "platform/vaults/rules/read": { params: T.PlatformVaultsRulesReadParams; result: T.PlatformVaultsRulesReadResult };
  "platform/vaults/rules/put": { params: T.PlatformVaultsRulesPutParams; result: T.PlatformVaultsRulesPutResult };
  "platform/universes/vaults/read": { params: T.PlatformUniversesVaultsReadParams; result: T.PlatformUniversesVaultsReadResult };
  "platform/universes/vaults/put": { params: T.PlatformUniversesVaultsPutParams; result: T.PlatformUniversesVaultsPutResult };
  "platform/templates/list": { params: T.PlatformTemplatesListParams; result: T.PlatformTemplatesListResult };
  "platform/templates/read": { params: T.PlatformTemplatesReadParams; result: T.PlatformTemplatesReadResult };
  "platform/templates/put": { params: T.PlatformTemplatesPutParams; result: T.PlatformTemplatesPutResult };
  "platform/templates/delete": { params: T.PlatformTemplatesDeleteParams; result: T.PlatformTemplatesDeleteResult };
  "platform/templates/apply": { params: T.PlatformTemplatesApplyParams; result: T.PlatformTemplatesApplyResult };
  "platform/universes/templates/read": { params: T.PlatformUniversesTemplatesReadParams; result: T.PlatformUniversesTemplatesReadResult };
  "platform/universes/templates/put": { params: T.PlatformUniversesTemplatesPutParams; result: T.PlatformUniversesTemplatesPutResult };
  "platform/universes/templates/apply": { params: T.PlatformUniversesTemplatesApplyParams; result: T.PlatformUniversesTemplatesApplyResult };
  "platform/universes/document/read": { params: T.PlatformUniversesDocumentReadParams; result: T.PlatformUniversesDocumentReadResult };
  "platform/universes/document/put": { params: T.PlatformUniversesDocumentPutParams; result: T.PlatformUniversesDocumentPutResult };
  "platform/universes/document/delete": { params: T.PlatformUniversesDocumentDeleteParams; result: T.PlatformUniversesDocumentDeleteResult };
}
export type PlatformOperationId = keyof PlatformOperationMap;
export type PlatformOperationParams<K extends PlatformOperationId> = PlatformOperationMap[K]["params"];
export type PlatformOperationResult<K extends PlatformOperationId> = PlatformOperationMap[K]["result"];
export const PLATFORM_OPERATIONS = {
  "platform/session/read": {
    "method": "GET",
    "path": "/api/v1/platform/session"
  },
  "platform/session/revoke": {
    "method": "DELETE",
    "path": "/api/v1/platform/session"
  },
  "platform/credentials/list": {
    "method": "GET",
    "path": "/api/v1/platform/credentials"
  },
  "platform/credentials/create": {
    "method": "POST",
    "path": "/api/v1/platform/credentials"
  },
  "platform/credentials/replace": {
    "method": "POST",
    "path": "/api/v1/platform/credentials/{keyId}/replace"
  },
  "platform/credentials/revoke": {
    "method": "DELETE",
    "path": "/api/v1/platform/credentials/{keyId}"
  },
  "platform/organizations/credentials/list": {
    "method": "GET",
    "path": "/api/v1/platform/organizations/{organizationId}/credentials"
  },
  "platform/service-users/credentials/list": {
    "method": "GET",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}/credentials"
  },
  "platform/service-users/credentials/create": {
    "method": "POST",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}/credentials"
  },
  "platform/service-users/credentials/replace": {
    "method": "POST",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}/credentials/{keyId}/replace"
  },
  "platform/service-users/credentials/put": {
    "method": "PUT",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}/credentials"
  },
  "platform/service-users/credentials/revoke": {
    "method": "DELETE",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}/credentials/{keyId}"
  },
  "platform/organizations/apps/put": {
    "method": "PUT",
    "path": "/api/v1/platform/organizations/{organizationId}/apps/by-handle/{handle}"
  },
  "platform/organizations/apps/list": {
    "method": "GET",
    "path": "/api/v1/platform/organizations/{organizationId}/apps"
  },
  "platform/organizations/apps/create": {
    "method": "POST",
    "path": "/api/v1/platform/organizations/{organizationId}/apps"
  },
  "platform/organizations/apps/read": {
    "method": "GET",
    "path": "/api/v1/platform/organizations/{organizationId}/apps/{clientId}"
  },
  "platform/organizations/apps/update": {
    "method": "PATCH",
    "path": "/api/v1/platform/organizations/{organizationId}/apps/{clientId}"
  },
  "platform/organizations/apps/rotate-secret": {
    "method": "POST",
    "path": "/api/v1/platform/organizations/{organizationId}/apps/{clientId}/rotate-secret"
  },
  "platform/organizations/apps/delete": {
    "method": "DELETE",
    "path": "/api/v1/platform/organizations/{organizationId}/apps/{clientId}"
  },
  "platform/users/list": {
    "method": "GET",
    "path": "/api/v1/platform/users"
  },
  "platform/users/get": {
    "method": "GET",
    "path": "/api/v1/platform/users/lookup"
  },
  "platform/users/put": {
    "method": "PUT",
    "path": "/api/v1/platform/users"
  },
  "platform/users/reset-identity": {
    "method": "POST",
    "path": "/api/v1/platform/users/{userId}/reset-identity"
  },
  "platform/users/suspend": {
    "method": "POST",
    "path": "/api/v1/platform/users/{userId}/suspend"
  },
  "platform/users/restore": {
    "method": "POST",
    "path": "/api/v1/platform/users/{userId}/restore"
  },
  "platform/settings/list": {
    "method": "GET",
    "path": "/api/v1/platform/settings"
  },
  "platform/settings/put": {
    "method": "PUT",
    "path": "/api/v1/platform/settings/{key}"
  },
  "platform/organizations/list": {
    "method": "GET",
    "path": "/api/v1/platform/organizations"
  },
  "platform/organizations/enroll": {
    "method": "POST",
    "path": "/api/v1/organizations/enroll"
  },
  "platform/organizations/create": {
    "method": "POST",
    "path": "/api/v1/platform/organizations"
  },
  "platform/organizations/ensure-personal": {
    "method": "PUT",
    "path": "/api/v1/platform/organizations/personal"
  },
  "platform/organizations/read": {
    "method": "GET",
    "path": "/api/v1/platform/organizations/{organizationId}"
  },
  "platform/organizations/update": {
    "method": "PATCH",
    "path": "/api/v1/platform/organizations/{organizationId}"
  },
  "platform/organizations/members/list": {
    "method": "GET",
    "path": "/api/v1/platform/organizations/{organizationId}/members"
  },
  "platform/organizations/members/put": {
    "method": "PUT",
    "path": "/api/v1/platform/organizations/{organizationId}/members/{userId}"
  },
  "platform/organizations/members/delete": {
    "method": "DELETE",
    "path": "/api/v1/platform/organizations/{organizationId}/members/{userId}"
  },
  "platform/organizations/service-users/list": {
    "method": "GET",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users"
  },
  "platform/organizations/service-users/create": {
    "method": "POST",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users"
  },
  "platform/organizations/service-users/update": {
    "method": "PATCH",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}"
  },
  "platform/service-users/federated-credentials/list": {
    "method": "GET",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}/federated-credentials"
  },
  "platform/service-users/federated-credentials/put": {
    "method": "PUT",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}/federated-credentials"
  },
  "platform/service-users/federated-credentials/delete": {
    "method": "DELETE",
    "path": "/api/v1/platform/organizations/{organizationId}/service-users/{serviceUserId}/federated-credentials/{credentialId}"
  },
  "platform/universes/adopt": {
    "method": "POST",
    "path": "/api/v1/platform/organizations/{organizationId}/universes/adopt"
  },
  "platform/universes/create": {
    "method": "POST",
    "path": "/api/v1/platform/organizations/{organizationId}/universes"
  },
  "platform/universes/update": {
    "method": "PATCH",
    "path": "/api/v1/platform/universes/{universe}"
  },
  "platform/universes/grants/list": {
    "method": "GET",
    "path": "/api/v1/platform/universes/{universe}/grants"
  },
  "platform/universes/grants/put": {
    "method": "PUT",
    "path": "/api/v1/platform/universes/{universe}/grants"
  },
  "platform/universes/grants/delete": {
    "method": "DELETE",
    "path": "/api/v1/platform/universes/{universe}/grants/{grantId}"
  },
  "platform/universes/read": {
    "method": "GET",
    "path": "/api/v1/platform/universes/{universe}"
  },
  "platform/universes/access-policy/read": {
    "method": "GET",
    "path": "/api/v1/platform/universes/{universe}/access-policy"
  },
  "platform/universes/access-policy/put": {
    "method": "PUT",
    "path": "/api/v1/platform/universes/{universe}/access-policy"
  },
  "platform/environment-providers/rules/list": {
    "method": "GET",
    "path": "/api/v1/platform/environment-provider-rules"
  },
  "platform/environment-providers/rules/read": {
    "method": "GET",
    "path": "/api/v1/platform/environment-providers/{providerId}/rules"
  },
  "platform/environment-providers/rules/put": {
    "method": "PUT",
    "path": "/api/v1/platform/environment-providers/{providerId}/rules"
  },
  "platform/universes/environment-providers/read": {
    "method": "GET",
    "path": "/api/v1/platform/universes/{universe}/environment-providers"
  },
  "platform/universes/environment-providers/put": {
    "method": "PUT",
    "path": "/api/v1/platform/universes/{universe}/environment-providers"
  },
  "platform/vaults/rules/list": {
    "method": "GET",
    "path": "/api/v1/platform/vault-rules"
  },
  "platform/vaults/rules/read": {
    "method": "GET",
    "path": "/api/v1/platform/vaults/{vault}/rules"
  },
  "platform/vaults/rules/put": {
    "method": "PUT",
    "path": "/api/v1/platform/vaults/{vault}/rules"
  },
  "platform/universes/vaults/read": {
    "method": "GET",
    "path": "/api/v1/platform/universes/{universe}/vaults"
  },
  "platform/universes/vaults/put": {
    "method": "PUT",
    "path": "/api/v1/platform/universes/{universe}/vaults"
  },
  "platform/templates/list": {
    "method": "GET",
    "path": "/api/v1/platform/templates"
  },
  "platform/templates/read": {
    "method": "GET",
    "path": "/api/v1/platform/templates/{template}"
  },
  "platform/templates/put": {
    "method": "PUT",
    "path": "/api/v1/platform/templates/{template}"
  },
  "platform/templates/delete": {
    "method": "DELETE",
    "path": "/api/v1/platform/templates/{template}"
  },
  "platform/templates/apply": {
    "method": "POST",
    "path": "/api/v1/platform/templates/{template}/apply"
  },
  "platform/universes/templates/read": {
    "method": "GET",
    "path": "/api/v1/platform/universes/{universe}/templates"
  },
  "platform/universes/templates/put": {
    "method": "PUT",
    "path": "/api/v1/platform/universes/{universe}/templates"
  },
  "platform/universes/templates/apply": {
    "method": "POST",
    "path": "/api/v1/platform/universes/{universe}/templates/apply"
  },
  "platform/universes/document/read": {
    "method": "GET",
    "path": "/api/v1/platform/universes/{universe}/document"
  },
  "platform/universes/document/put": {
    "method": "PUT",
    "path": "/api/v1/platform/universes/{universe}/document"
  },
  "platform/universes/document/delete": {
    "method": "DELETE",
    "path": "/api/v1/platform/universes/{universe}/document"
  }
} as const;
