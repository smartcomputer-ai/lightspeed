/* Generated from platform/shared/contract by scripts/generate-platform.mjs. Do not edit. */

export interface PlatformApi {}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformConnectionDetails".
 */
export interface PlatformConnectionDetails {
  principal: {
    /**
     * A person, an organization's service user, or a deployment workload: a pipeline the federation file names, which holds only the deployment actions the file gives it.
     */
    kind: "user" | "serviceUser" | "deploymentWorkload";
    id: string;
    name: string;
    /**
     * Whether the principal is a Platform Admin. Credential restrictions still apply to every operation.
     */
    platformAdmin: boolean;
    /**
     * The deployment actions the principal holds: all of them for a Platform Admin, those the federation file gives a deployment workload, none otherwise. Credential restrictions still apply. An older Platform leaves this out; clients then fall back to platformAdmin.
     */
    deploymentActions?: (
      | "administerOrganizations"
      | "createOrganization"
      | "setUniverseQuota"
      | "manageUsers"
      | "readAudit"
      | "configureDeployment"
      | "manageVaults"
      | "manageTemplates"
      | "managePersonalUniverses"
      | "manageUnclaimedUniverses"
      | "purgeSessions"
      | "provisionCompanyUsers"
      | "resetCompanyIdentities"
      | "manageMemberships"
    )[];
  };
  credential: {
    /**
     * `oauthApp` is a token an organization app obtained when the person signed in to it.
     */
    kind: "session" | "cliSession" | "personalKey" | "serviceUserKey" | "federated" | "oauthApp";
    /**
     * The credential's id; for a deployment workload, its name; for an app token, the app's client id.
     */
    id: string;
  };
  organizations: {
    id: string;
    name: string;
    role: "member" | "creator" | "admin";
  }[];
  restrictions: {
    /**
     * @maxItems 1000
     */
    organizationIds?: string[];
    /**
     * @maxItems 1000
     */
    universeIds?: string[];
    /**
     * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
     *
     * @maxItems 1000
     */
    operations?: string[];
    readOnly?: boolean;
    allowUniverseCreation?: boolean;
    /**
     * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
     */
    allowServiceUserKeys?: boolean;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformSessionReadParams".
 */
export interface PlatformSessionReadParams {}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformSessionReadResult".
 */
export interface PlatformSessionReadResult {
  principal: {
    /**
     * A person, an organization's service user, or a deployment workload: a pipeline the federation file names, which holds only the deployment actions the file gives it.
     */
    kind: "user" | "serviceUser" | "deploymentWorkload";
    id: string;
    name: string;
    email: string | null;
  };
  credential: {
    /**
     * `oauthApp` is a token an organization app obtained when the person signed in to it.
     */
    kind: "session" | "cliSession" | "personalKey" | "serviceUserKey" | "federated" | "oauthApp";
    /**
     * The credential's id; for a deployment workload, its name; for an app token, the app's client id.
     */
    id: string;
  };
  session: {
    id: string;
    createdAt: string;
    expiresAt: string;
  } | null;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformSessionRevokeParams".
 */
export interface PlatformSessionRevokeParams {}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformSessionRevokeResult".
 */
export interface PlatformSessionRevokeResult {
  revoked: true;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformCredentialsListParams".
 */
export interface PlatformCredentialsListParams {}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformCredentialsListResult".
 */
export interface PlatformCredentialsListResult {
  credentials: {
    id: string;
    name: string;
    prefix: string | null;
    start: string | null;
    createdAt: string;
    /**
     * Null for a key that never expires.
     */
    expiresAt: string | null;
    enabled: boolean;
    lastUsedAt: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformCredentialsCreateParams".
 */
export interface PlatformCredentialsCreateParams {
  name: string;
  /**
   * Days until the key expires. Omitted uses the deployment default; null creates a key that never expires, which a deployment maximum refuses.
   */
  expiresInDays?: number | null;
  restrictions?: {
    /**
     * @maxItems 1000
     */
    organizationIds?: string[];
    /**
     * @maxItems 1000
     */
    universeIds?: string[];
    /**
     * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
     *
     * @maxItems 1000
     */
    operations?: string[];
    readOnly?: boolean;
    allowUniverseCreation?: boolean;
    /**
     * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
     */
    allowServiceUserKeys?: boolean;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformCredentialsCreateResult".
 */
export interface PlatformCredentialsCreateResult {
  credential: {
    id: string;
    name: string;
    prefix: string | null;
    start: string | null;
    createdAt: string;
    /**
     * Null for a key that never expires.
     */
    expiresAt: string | null;
    enabled: boolean;
    lastUsedAt: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
  };
  secret: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformCredentialsReplaceParams".
 */
export interface PlatformCredentialsReplaceParams {
  keyId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformCredentialsReplaceResult".
 */
export interface PlatformCredentialsReplaceResult {
  credential: {
    id: string;
    name: string;
    prefix: string | null;
    start: string | null;
    createdAt: string;
    /**
     * Null for a key that never expires.
     */
    expiresAt: string | null;
    enabled: boolean;
    lastUsedAt: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
  };
  secret: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformCredentialsRevokeParams".
 */
export interface PlatformCredentialsRevokeParams {
  keyId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformCredentialsRevokeResult".
 */
export interface PlatformCredentialsRevokeResult {
  revoked: true;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsCredentialsListParams".
 */
export interface PlatformOrganizationsCredentialsListParams {
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsCredentialsListResult".
 */
export interface PlatformOrganizationsCredentialsListResult {
  /**
   * Keys that can reach the organization: its service users' keys, and personal keys of people with a role in it whose restrictions allow it.
   */
  credentials: {
    id: string;
    name: string;
    prefix: string | null;
    start: string | null;
    createdAt: string;
    /**
     * Null for a key that never expires.
     */
    expiresAt: string | null;
    enabled: boolean;
    lastUsedAt: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
    owner:
      | {
          kind: "user";
          id: string;
          name: string;
          email: string;
        }
      | {
          kind: "serviceUser";
          id: string;
          name: string;
          enabled: boolean;
        };
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsListParams".
 */
export interface PlatformServiceUsersCredentialsListParams {
  organizationId: string;
  serviceUserId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsListResult".
 */
export interface PlatformServiceUsersCredentialsListResult {
  credentials: {
    id: string;
    name: string;
    prefix: string | null;
    start: string | null;
    createdAt: string;
    /**
     * Null for a key that never expires.
     */
    expiresAt: string | null;
    enabled: boolean;
    lastUsedAt: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsCreateParams".
 */
export interface PlatformServiceUsersCredentialsCreateParams {
  name: string;
  /**
   * Days until the key expires. Omitted uses the deployment default; null creates a key that never expires, which a deployment maximum refuses.
   */
  expiresInDays?: number | null;
  restrictions?: {
    /**
     * @maxItems 1000
     */
    organizationIds?: string[];
    /**
     * @maxItems 1000
     */
    universeIds?: string[];
    /**
     * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
     *
     * @maxItems 1000
     */
    operations?: string[];
    readOnly?: boolean;
    allowUniverseCreation?: boolean;
    /**
     * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
     */
    allowServiceUserKeys?: boolean;
  };
  organizationId: string;
  serviceUserId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsCreateResult".
 */
export interface PlatformServiceUsersCredentialsCreateResult {
  credential: {
    id: string;
    name: string;
    prefix: string | null;
    start: string | null;
    createdAt: string;
    /**
     * Null for a key that never expires.
     */
    expiresAt: string | null;
    enabled: boolean;
    lastUsedAt: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
  };
  secret: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsReplaceParams".
 */
export interface PlatformServiceUsersCredentialsReplaceParams {
  organizationId: string;
  serviceUserId: string;
  keyId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsReplaceResult".
 */
export interface PlatformServiceUsersCredentialsReplaceResult {
  credential: {
    id: string;
    name: string;
    prefix: string | null;
    start: string | null;
    createdAt: string;
    /**
     * Null for a key that never expires.
     */
    expiresAt: string | null;
    enabled: boolean;
    lastUsedAt: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
  };
  secret: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsPutParams".
 */
export interface PlatformServiceUsersCredentialsPutParams {
  /**
   * Identifies the key among the service user's keys.
   */
  name: string;
  /**
   * The key's secret: `lsa_` followed by at least 64 letters, digits, `-` or `_`. `lightspeed platform api-key generate-secret` makes one.
   */
  secret: string;
  /**
   * When the key stops working. Omitted or null: never, which a deployment maximum refuses.
   */
  expiresAt?: string | null;
  restrictions?: {
    /**
     * @maxItems 1000
     */
    organizationIds?: string[];
    /**
     * @maxItems 1000
     */
    universeIds?: string[];
    /**
     * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
     *
     * @maxItems 1000
     */
    operations?: string[];
    readOnly?: boolean;
    allowUniverseCreation?: boolean;
    /**
     * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
     */
    allowServiceUserKeys?: boolean;
  };
  /**
   * Report what would change without changing it.
   */
  dryRun?: boolean;
  organizationId: string;
  serviceUserId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsPutResult".
 */
export interface PlatformServiceUsersCredentialsPutResult {
  /**
   * Null only for a dry run that would create the key.
   */
  credential: {
    id: string;
    name: string;
    prefix: string | null;
    start: string | null;
    createdAt: string;
    /**
     * Null for a key that never expires.
     */
    expiresAt: string | null;
    enabled: boolean;
    lastUsedAt: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
  } | null;
  created: boolean;
  secretReplaced: boolean;
  /**
   * Settings that differed and were, or would be, changed.
   */
  updated: ("restrictions" | "expiresAt")[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsRevokeParams".
 */
export interface PlatformServiceUsersCredentialsRevokeParams {
  organizationId: string;
  serviceUserId: string;
  keyId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersCredentialsRevokeResult".
 */
export interface PlatformServiceUsersCredentialsRevokeResult {
  revoked: true;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsPutParams".
 */
export interface PlatformOrganizationsAppsPutParams {
  name: string;
  /**
   * Where the Platform may send authorization codes, compared exactly. https, or http on localhost for development.
   *
   * @minItems 1
   * @maxItems 20
   */
  redirectUris:
    | [string]
    | [string, string]
    | [string, string, string]
    | [string, string, string, string]
    | [string, string, string, string, string]
    | [string, string, string, string, string, string]
    | [string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string, string, string]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ];
  /**
   * The universes the app's tokens can reach. Inside them, the signed-in person's own current access applies.
   */
  universes:
    | {
        kind: "selected";
        /**
         * Runtime universe ids in the organization.
         *
         * @maxItems 1000
         */
        universeIds: string[];
      }
    | {
        /**
         * Every universe in the organization, including ones created later.
         */
        kind: "organization";
      };
  /**
   * How the app presents its secret at the token endpoint. Default client_secret_basic.
   */
  tokenEndpointAuthMethod?: "client_secret_basic" | "client_secret_post";
  organizationId: string;
  handle: string;
  /**
   * App secret from the installer's secret store, with lsc_ followed by 32 to 128 base64url characters.
   */
  clientSecret: string;
  enabled?: boolean;
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsPutResult".
 */
export interface PlatformOrganizationsAppsPutResult {
  /**
   * Null when previewing a new registration.
   */
  clientId: string | null;
  action: "create" | "update" | "unchanged";
  updated: string[];
  secretReplaced: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsListParams".
 */
export interface PlatformOrganizationsAppsListParams {
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsListResult".
 */
export interface PlatformOrganizationsAppsListResult {
  apps: {
    /**
     * Stable organization-local handle for a declaratively provisioned app.
     */
    handle?: string;
    clientId: string;
    name: string;
    organizationId: string;
    redirectUris: string[];
    enabled: boolean;
    /**
     * The universes the app's tokens can reach. Inside them, the signed-in person's own current access applies.
     */
    universes:
      | {
          kind: "selected";
          /**
           * Runtime universe ids in the organization.
           *
           * @maxItems 1000
           */
          universeIds: string[];
        }
      | {
          /**
           * Every universe in the organization, including ones created later.
           */
          kind: "organization";
        };
    /**
     * How the app presents its secret at the token endpoint. Default client_secret_basic.
     */
    tokenEndpointAuthMethod: "client_secret_basic" | "client_secret_post";
    createdBy: string;
    createdAt: string;
    updatedAt: string;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsCreateParams".
 */
export interface PlatformOrganizationsAppsCreateParams {
  name: string;
  /**
   * Where the Platform may send authorization codes, compared exactly. https, or http on localhost for development.
   *
   * @minItems 1
   * @maxItems 20
   */
  redirectUris:
    | [string]
    | [string, string]
    | [string, string, string]
    | [string, string, string, string]
    | [string, string, string, string, string]
    | [string, string, string, string, string, string]
    | [string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string, string, string]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ];
  /**
   * The universes the app's tokens can reach. Inside them, the signed-in person's own current access applies.
   */
  universes:
    | {
        kind: "selected";
        /**
         * Runtime universe ids in the organization.
         *
         * @maxItems 1000
         */
        universeIds: string[];
      }
    | {
        /**
         * Every universe in the organization, including ones created later.
         */
        kind: "organization";
      };
  /**
   * How the app presents its secret at the token endpoint. Default client_secret_basic.
   */
  tokenEndpointAuthMethod?: "client_secret_basic" | "client_secret_post";
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsCreateResult".
 */
export interface PlatformOrganizationsAppsCreateResult {
  app: {
    /**
     * Stable organization-local handle for a declaratively provisioned app.
     */
    handle?: string;
    clientId: string;
    name: string;
    organizationId: string;
    redirectUris: string[];
    enabled: boolean;
    /**
     * The universes the app's tokens can reach. Inside them, the signed-in person's own current access applies.
     */
    universes:
      | {
          kind: "selected";
          /**
           * Runtime universe ids in the organization.
           *
           * @maxItems 1000
           */
          universeIds: string[];
        }
      | {
          /**
           * Every universe in the organization, including ones created later.
           */
          kind: "organization";
        };
    /**
     * How the app presents its secret at the token endpoint. Default client_secret_basic.
     */
    tokenEndpointAuthMethod: "client_secret_basic" | "client_secret_post";
    createdBy: string;
    createdAt: string;
    updatedAt: string;
  };
  /**
   * Shown once. Store it in the app's secret store.
   */
  clientSecret: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsReadParams".
 */
export interface PlatformOrganizationsAppsReadParams {
  organizationId: string;
  clientId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsReadResult".
 */
export interface PlatformOrganizationsAppsReadResult {
  app: {
    /**
     * Stable organization-local handle for a declaratively provisioned app.
     */
    handle?: string;
    clientId: string;
    name: string;
    organizationId: string;
    redirectUris: string[];
    enabled: boolean;
    /**
     * The universes the app's tokens can reach. Inside them, the signed-in person's own current access applies.
     */
    universes:
      | {
          kind: "selected";
          /**
           * Runtime universe ids in the organization.
           *
           * @maxItems 1000
           */
          universeIds: string[];
        }
      | {
          /**
           * Every universe in the organization, including ones created later.
           */
          kind: "organization";
        };
    /**
     * How the app presents its secret at the token endpoint. Default client_secret_basic.
     */
    tokenEndpointAuthMethod: "client_secret_basic" | "client_secret_post";
    createdBy: string;
    createdAt: string;
    updatedAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsUpdateParams".
 */
export interface PlatformOrganizationsAppsUpdateParams {
  name?: string;
  /**
   * Where the Platform may send authorization codes, compared exactly. https, or http on localhost for development.
   *
   * @minItems 1
   * @maxItems 20
   */
  redirectUris?:
    | [string]
    | [string, string]
    | [string, string, string]
    | [string, string, string, string]
    | [string, string, string, string, string]
    | [string, string, string, string, string, string]
    | [string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string, string, string]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ];
  /**
   * The universes the app's tokens can reach. Inside them, the signed-in person's own current access applies.
   */
  universes?:
    | {
        kind: "selected";
        /**
         * Runtime universe ids in the organization.
         *
         * @maxItems 1000
         */
        universeIds: string[];
      }
    | {
        /**
         * Every universe in the organization, including ones created later.
         */
        kind: "organization";
      };
  /**
   * How the app presents its secret at the token endpoint. Default client_secret_basic.
   */
  tokenEndpointAuthMethod?: "client_secret_basic" | "client_secret_post";
  /**
   * Disabling revokes every token the app holds.
   */
  enabled?: boolean;
  organizationId: string;
  clientId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsUpdateResult".
 */
export interface PlatformOrganizationsAppsUpdateResult {
  app: {
    /**
     * Stable organization-local handle for a declaratively provisioned app.
     */
    handle?: string;
    clientId: string;
    name: string;
    organizationId: string;
    redirectUris: string[];
    enabled: boolean;
    /**
     * The universes the app's tokens can reach. Inside them, the signed-in person's own current access applies.
     */
    universes:
      | {
          kind: "selected";
          /**
           * Runtime universe ids in the organization.
           *
           * @maxItems 1000
           */
          universeIds: string[];
        }
      | {
          /**
           * Every universe in the organization, including ones created later.
           */
          kind: "organization";
        };
    /**
     * How the app presents its secret at the token endpoint. Default client_secret_basic.
     */
    tokenEndpointAuthMethod: "client_secret_basic" | "client_secret_post";
    createdBy: string;
    createdAt: string;
    updatedAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsRotateSecretParams".
 */
export interface PlatformOrganizationsAppsRotateSecretParams {
  organizationId: string;
  clientId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsRotateSecretResult".
 */
export interface PlatformOrganizationsAppsRotateSecretResult {
  app: {
    /**
     * Stable organization-local handle for a declaratively provisioned app.
     */
    handle?: string;
    clientId: string;
    name: string;
    organizationId: string;
    redirectUris: string[];
    enabled: boolean;
    /**
     * The universes the app's tokens can reach. Inside them, the signed-in person's own current access applies.
     */
    universes:
      | {
          kind: "selected";
          /**
           * Runtime universe ids in the organization.
           *
           * @maxItems 1000
           */
          universeIds: string[];
        }
      | {
          /**
           * Every universe in the organization, including ones created later.
           */
          kind: "organization";
        };
    /**
     * How the app presents its secret at the token endpoint. Default client_secret_basic.
     */
    tokenEndpointAuthMethod: "client_secret_basic" | "client_secret_post";
    createdBy: string;
    createdAt: string;
    updatedAt: string;
  };
  /**
   * Shown once. Store it in the app's secret store.
   */
  clientSecret: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsDeleteParams".
 */
export interface PlatformOrganizationsAppsDeleteParams {
  organizationId: string;
  clientId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsAppsDeleteResult".
 */
export interface PlatformOrganizationsAppsDeleteResult {
  deleted: true;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersListParams".
 */
export interface PlatformUsersListParams {
  cursor?: string;
  limit?: number;
  identitySource?: "local" | "company";
  bindingState?: "local" | "unbound" | "bound";
  /**
   * Active means not suspended; it does not imply SSO admission.
   */
  status?: "active" | "suspended";
  email?: string;
  /**
   * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
   */
  externalId?: string;
  /**
   * Substring of the name, email or external ID.
   */
  search?: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersListResult".
 */
export interface PlatformUsersListResult {
  users: {
    id: string;
    name: string;
    email: string;
    emailVerified: boolean;
    role: string;
    emergencyAdmin: boolean;
    identitySource: "local" | "company";
    externalId: string | null;
    bindingState: "local" | "unbound" | "bound";
    suspended: boolean;
    identity: {
      issuer: string;
      subject: string;
    } | null;
    /**
     * The only issuer allowed to claim a pending binding.
     */
    expectedIssuer: string | null;
    revision: number;
    createdAt: string;
    provisionedAt: string | null;
    providerCheckedAt: string | null;
  }[];
  nextCursor: string | null;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersGetParams".
 */
export interface PlatformUsersGetParams {
  userId?: string;
  /**
   * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
   */
  externalId?: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersGetResult".
 */
export interface PlatformUsersGetResult {
  user: {
    id: string;
    name: string;
    email: string;
    emailVerified: boolean;
    role: string;
    emergencyAdmin: boolean;
    identitySource: "local" | "company";
    externalId: string | null;
    bindingState: "local" | "unbound" | "bound";
    suspended: boolean;
    identity: {
      issuer: string;
      subject: string;
    } | null;
    /**
     * The only issuer allowed to claim a pending binding.
     */
    expectedIssuer: string | null;
    revision: number;
    createdAt: string;
    provisionedAt: string | null;
    providerCheckedAt: string | null;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersPutParams".
 */
export interface PlatformUsersPutParams {
  /**
   * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
   */
  externalId: string;
  name: string;
  email: string;
  /**
   * Pre-bind the exact company issuer and subject instead of waiting for a matching first login.
   */
  identity?: {
    issuer: string;
    subject: string;
  };
  /**
   * Explicitly associate an existing company user with this external ID. Requires expectedRevision.
   */
  adoptUserId?: string;
  expectedRevision?: number;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersPutResult".
 */
export interface PlatformUsersPutResult {
  user: {
    id: string;
    name: string;
    email: string;
    emailVerified: boolean;
    role: string;
    emergencyAdmin: boolean;
    identitySource: "local" | "company";
    externalId: string | null;
    bindingState: "local" | "unbound" | "bound";
    suspended: boolean;
    identity: {
      issuer: string;
      subject: string;
    } | null;
    /**
     * The only issuer allowed to claim a pending binding.
     */
    expectedIssuer: string | null;
    revision: number;
    createdAt: string;
    provisionedAt: string | null;
    providerCheckedAt: string | null;
  };
  created: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersResetIdentityParams".
 */
export interface PlatformUsersResetIdentityParams {
  userId: string;
  expectedRevision: number;
  /**
   * Administrative reason for the audit log.
   */
  reason: string;
  /**
   * Exact replacement identity; omit to await a new binding from the configured issuer.
   */
  identity?: {
    issuer: string;
    subject: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersResetIdentityResult".
 */
export interface PlatformUsersResetIdentityResult {
  user: {
    id: string;
    name: string;
    email: string;
    emailVerified: boolean;
    role: string;
    emergencyAdmin: boolean;
    identitySource: "local" | "company";
    externalId: string | null;
    bindingState: "local" | "unbound" | "bound";
    suspended: boolean;
    identity: {
      issuer: string;
      subject: string;
    } | null;
    /**
     * The only issuer allowed to claim a pending binding.
     */
    expectedIssuer: string | null;
    revision: number;
    createdAt: string;
    provisionedAt: string | null;
    providerCheckedAt: string | null;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersSuspendParams".
 */
export interface PlatformUsersSuspendParams {
  userId: string;
  expectedRevision?: number;
  /**
   * Administrative reason for the audit log.
   */
  reason: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersSuspendResult".
 */
export interface PlatformUsersSuspendResult {
  user: {
    id: string;
    name: string;
    email: string;
    emailVerified: boolean;
    role: string;
    emergencyAdmin: boolean;
    identitySource: "local" | "company";
    externalId: string | null;
    bindingState: "local" | "unbound" | "bound";
    suspended: boolean;
    identity: {
      issuer: string;
      subject: string;
    } | null;
    /**
     * The only issuer allowed to claim a pending binding.
     */
    expectedIssuer: string | null;
    revision: number;
    createdAt: string;
    provisionedAt: string | null;
    providerCheckedAt: string | null;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersRestoreParams".
 */
export interface PlatformUsersRestoreParams {
  userId: string;
  expectedRevision?: number;
  /**
   * Administrative reason for the audit log.
   */
  reason: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUsersRestoreResult".
 */
export interface PlatformUsersRestoreResult {
  user: {
    id: string;
    name: string;
    email: string;
    emailVerified: boolean;
    role: string;
    emergencyAdmin: boolean;
    identitySource: "local" | "company";
    externalId: string | null;
    bindingState: "local" | "unbound" | "bound";
    suspended: boolean;
    identity: {
      issuer: string;
      subject: string;
    } | null;
    /**
     * The only issuer allowed to claim a pending binding.
     */
    expectedIssuer: string | null;
    revision: number;
    createdAt: string;
    provisionedAt: string | null;
    providerCheckedAt: string | null;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformSettingsListParams".
 */
export interface PlatformSettingsListParams {}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformSettingsListResult".
 */
export interface PlatformSettingsListResult {
  settings: {
    key: "personalOrganizations" | "personalUniverseQuota" | "sharedUniverseQuota" | "registrationKeysAdminOnly";
    /**
     * The value in effect.
     */
    value: boolean | number;
    /**
     * Where the value comes from: the deployment's environment (which cannot be changed here), a value set here, or the built-in default.
     */
    source: "environment" | "platform" | "default";
    defaultValue: boolean | number;
    /**
     * The environment variable that sets this value for the whole deployment.
     */
    environmentVariable: string;
    /**
     * When the value set here was last changed.
     */
    updatedAt: string | null;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformSettingsPutParams".
 */
export interface PlatformSettingsPutParams {
  key: "personalOrganizations" | "personalUniverseQuota" | "sharedUniverseQuota" | "registrationKeysAdminOnly";
  /**
   * The new value; null returns the setting to its default.
   */
  value: (boolean | number) | null;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformSettingsPutResult".
 */
export interface PlatformSettingsPutResult {
  setting: {
    key: "personalOrganizations" | "personalUniverseQuota" | "sharedUniverseQuota" | "registrationKeysAdminOnly";
    /**
     * The value in effect.
     */
    value: boolean | number;
    /**
     * Where the value comes from: the deployment's environment (which cannot be changed here), a value set here, or the built-in default.
     */
    source: "environment" | "platform" | "default";
    defaultValue: boolean | number;
    /**
     * The environment variable that sets this value for the whole deployment.
     */
    environmentVariable: string;
    /**
     * When the value set here was last changed.
     */
    updatedAt: string | null;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsListParams".
 */
export interface PlatformOrganizationsListParams {}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsListResult".
 */
export interface PlatformOrganizationsListResult {
  /**
   * The organizations the caller holds a role in, or administers. A deployment workload that manages providers, vaults, templates or memberships gets every shared organization as its id, handle and name only.
   */
  organizations: (
    | {
        id: string;
        name: string;
        /**
         * The organization's deployment-unique name.
         */
        handle: string;
        personal: boolean;
        /**
         * The highest organization role the caller holds, for display.
         */
        role: ("member" | "creator" | "admin") | null;
        /**
         * Whether the caller holds a role here itself, rather than only through platform administration. Absent means it does.
         */
        direct?: boolean;
        /**
         * What the caller may do in the organization: the union of every role it holds there.
         */
        actions: ("createUniverse" | "administerUniverses" | "manageMembers" | "manageServiceUsers" | "managePolicy")[];
        /**
         * How many universes the organization may hold.
         */
        universeQuota: number;
        /**
         * Whether the organization has its own universe limit, or follows the deployment default for its kind.
         */
        universeQuotaSource: "organization" | "deployment";
        /**
         * Whether the caller may create a universe here now: it holds createUniverse and the organization is under its universe limit.
         */
        canCreateUniverse: boolean;
        universeCount?: number;
        /**
         * The universe role every member person holds on every universe in the organization; null gives members access only through grants.
         */
        baseUniverseRole: ("viewer" | "contributor" | "operator" | "owner") | null;
        defaultProtected: boolean;
        requireProtected: boolean;
        membershipPolicy?: {
          /**
           * @maxItems 1000
           */
          members?: (
            | {
                email: string;
                role: "member" | "creator" | "admin";
              }
            | {
                issuer: string;
                subject: string;
                role: "member" | "creator" | "admin";
              }
            | {
                /**
                 * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
                 */
                externalId: string;
                role: "member" | "creator" | "admin";
              }
            | {
                userId: string;
                role: "member" | "creator" | "admin";
              }
          )[];
          /**
           * @maxItems 1000
           */
          directoryGroupMappings?: {
            issuer: string;
            group: string;
            role: "member" | "creator" | "admin";
          }[];
        };
        enrollment?: {
          issuer: string;
          subject: string;
          subjectPattern: string;
        };
        createdAt: string;
      }
    | {
        id: string;
        name: string;
        /**
         * The organization's deployment-unique name.
         */
        handle: string;
      }
  )[];
  canCreate: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsEnrollParams".
 */
export interface PlatformOrganizationsEnrollParams {
  handle: string;
  name: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsEnrollResult".
 */
export interface PlatformOrganizationsEnrollResult {
  organizationId: string;
  /**
   * True when this request created the organization; false when the workload already belongs to it.
   */
  enrolled: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsCreateParams".
 */
export interface PlatformOrganizationsCreateParams {
  name: string;
  handle: string;
  initialAdminUserId?: string;
  /**
   * The organization's own universe limit; omitted or null follows the deployment default.
   */
  universeQuota?: number | null;
  baseUniverseRole?: ("viewer" | "contributor" | "operator" | "owner") | null;
  defaultProtected?: boolean;
  requireProtected?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsCreateResult".
 */
export interface PlatformOrganizationsCreateResult {
  organization: {
    id: string;
    name: string;
    /**
     * The organization's deployment-unique name.
     */
    handle: string;
    personal: boolean;
    /**
     * The highest organization role the caller holds, for display.
     */
    role: ("member" | "creator" | "admin") | null;
    /**
     * Whether the caller holds a role here itself, rather than only through platform administration. Absent means it does.
     */
    direct?: boolean;
    /**
     * What the caller may do in the organization: the union of every role it holds there.
     */
    actions: ("createUniverse" | "administerUniverses" | "manageMembers" | "manageServiceUsers" | "managePolicy")[];
    /**
     * How many universes the organization may hold.
     */
    universeQuota: number;
    /**
     * Whether the organization has its own universe limit, or follows the deployment default for its kind.
     */
    universeQuotaSource: "organization" | "deployment";
    /**
     * Whether the caller may create a universe here now: it holds createUniverse and the organization is under its universe limit.
     */
    canCreateUniverse: boolean;
    universeCount?: number;
    /**
     * The universe role every member person holds on every universe in the organization; null gives members access only through grants.
     */
    baseUniverseRole: ("viewer" | "contributor" | "operator" | "owner") | null;
    defaultProtected: boolean;
    requireProtected: boolean;
    membershipPolicy?: {
      /**
       * @maxItems 1000
       */
      members?: (
        | {
            email: string;
            role: "member" | "creator" | "admin";
          }
        | {
            issuer: string;
            subject: string;
            role: "member" | "creator" | "admin";
          }
        | {
            /**
             * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
             */
            externalId: string;
            role: "member" | "creator" | "admin";
          }
        | {
            userId: string;
            role: "member" | "creator" | "admin";
          }
      )[];
      /**
       * @maxItems 1000
       */
      directoryGroupMappings?: {
        issuer: string;
        group: string;
        role: "member" | "creator" | "admin";
      }[];
    };
    enrollment?: {
      issuer: string;
      subject: string;
      subjectPattern: string;
    };
    createdAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsEnsurePersonalParams".
 */
export interface PlatformOrganizationsEnsurePersonalParams {
  /**
   * Handle for a new personal organization. An existing personal organization keeps its handle.
   */
  handle: string;
  /**
   * Find a person by email, issuer and subject, Platform user ID or directory external ID. An email can also provision a company user before first sign-in.
   */
  personal:
    | {
        userId: string;
      }
    | {
        /**
         * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
         */
        externalId: string;
      }
    | {
        issuer: string;
        subject: string;
      }
    | {
        email: string;
        name?: string;
        /**
         * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
         */
        externalId?: string;
        /**
         * Pre-bind the exact company issuer and subject instead of waiting for a matching first login.
         */
        identity?: {
          issuer: string;
          subject: string;
        };
      };
  /**
   * Preview without creating a user, organization or membership.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsEnsurePersonalResult".
 */
export interface PlatformOrganizationsEnsurePersonalResult {
  /**
   * Null only when previewing a new organization.
   */
  organizationId: string | null;
  /**
   * The organization's actual handle, which may differ from the requested handle.
   */
  handle: string;
  /**
   * Whether this call created the organization or would create it in a dry run.
   */
  created: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsReadParams".
 */
export interface PlatformOrganizationsReadParams {
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsReadResult".
 */
export interface PlatformOrganizationsReadResult {
  organization: {
    id: string;
    name: string;
    /**
     * The organization's deployment-unique name.
     */
    handle: string;
    personal: boolean;
    /**
     * The highest organization role the caller holds, for display.
     */
    role: ("member" | "creator" | "admin") | null;
    /**
     * Whether the caller holds a role here itself, rather than only through platform administration. Absent means it does.
     */
    direct?: boolean;
    /**
     * What the caller may do in the organization: the union of every role it holds there.
     */
    actions: ("createUniverse" | "administerUniverses" | "manageMembers" | "manageServiceUsers" | "managePolicy")[];
    /**
     * How many universes the organization may hold.
     */
    universeQuota: number;
    /**
     * Whether the organization has its own universe limit, or follows the deployment default for its kind.
     */
    universeQuotaSource: "organization" | "deployment";
    /**
     * Whether the caller may create a universe here now: it holds createUniverse and the organization is under its universe limit.
     */
    canCreateUniverse: boolean;
    universeCount?: number;
    /**
     * The universe role every member person holds on every universe in the organization; null gives members access only through grants.
     */
    baseUniverseRole: ("viewer" | "contributor" | "operator" | "owner") | null;
    defaultProtected: boolean;
    requireProtected: boolean;
    membershipPolicy?: {
      /**
       * @maxItems 1000
       */
      members?: (
        | {
            email: string;
            role: "member" | "creator" | "admin";
          }
        | {
            issuer: string;
            subject: string;
            role: "member" | "creator" | "admin";
          }
        | {
            /**
             * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
             */
            externalId: string;
            role: "member" | "creator" | "admin";
          }
        | {
            userId: string;
            role: "member" | "creator" | "admin";
          }
      )[];
      /**
       * @maxItems 1000
       */
      directoryGroupMappings?: {
        issuer: string;
        group: string;
        role: "member" | "creator" | "admin";
      }[];
    };
    enrollment?: {
      issuer: string;
      subject: string;
      subjectPattern: string;
    };
    createdAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsUpdateParams".
 */
export interface PlatformOrganizationsUpdateParams {
  name?: string;
  /**
   * The organization's own universe limit; null returns it to the deployment default.
   */
  universeQuota?: number | null;
  baseUniverseRole?: ("viewer" | "contributor" | "operator" | "owner") | null;
  defaultProtected?: boolean;
  requireProtected?: boolean;
  membershipPolicy?: {
    /**
     * @maxItems 1000
     */
    members?: (
      | {
          email: string;
          role: "member" | "creator" | "admin";
        }
      | {
          issuer: string;
          subject: string;
          role: "member" | "creator" | "admin";
        }
      | {
          /**
           * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
           */
          externalId: string;
          role: "member" | "creator" | "admin";
        }
      | {
          userId: string;
          role: "member" | "creator" | "admin";
        }
    )[];
    /**
     * @maxItems 1000
     */
    directoryGroupMappings?: {
      issuer: string;
      group: string;
      role: "member" | "creator" | "admin";
    }[];
  };
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsUpdateResult".
 */
export interface PlatformOrganizationsUpdateResult {
  organization: {
    id: string;
    name: string;
    /**
     * The organization's deployment-unique name.
     */
    handle: string;
    personal: boolean;
    /**
     * The highest organization role the caller holds, for display.
     */
    role: ("member" | "creator" | "admin") | null;
    /**
     * Whether the caller holds a role here itself, rather than only through platform administration. Absent means it does.
     */
    direct?: boolean;
    /**
     * What the caller may do in the organization: the union of every role it holds there.
     */
    actions: ("createUniverse" | "administerUniverses" | "manageMembers" | "manageServiceUsers" | "managePolicy")[];
    /**
     * How many universes the organization may hold.
     */
    universeQuota: number;
    /**
     * Whether the organization has its own universe limit, or follows the deployment default for its kind.
     */
    universeQuotaSource: "organization" | "deployment";
    /**
     * Whether the caller may create a universe here now: it holds createUniverse and the organization is under its universe limit.
     */
    canCreateUniverse: boolean;
    universeCount?: number;
    /**
     * The universe role every member person holds on every universe in the organization; null gives members access only through grants.
     */
    baseUniverseRole: ("viewer" | "contributor" | "operator" | "owner") | null;
    defaultProtected: boolean;
    requireProtected: boolean;
    membershipPolicy?: {
      /**
       * @maxItems 1000
       */
      members?: (
        | {
            email: string;
            role: "member" | "creator" | "admin";
          }
        | {
            issuer: string;
            subject: string;
            role: "member" | "creator" | "admin";
          }
        | {
            /**
             * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
             */
            externalId: string;
            role: "member" | "creator" | "admin";
          }
        | {
            userId: string;
            role: "member" | "creator" | "admin";
          }
      )[];
      /**
       * @maxItems 1000
       */
      directoryGroupMappings?: {
        issuer: string;
        group: string;
        role: "member" | "creator" | "admin";
      }[];
    };
    enrollment?: {
      issuer: string;
      subject: string;
      subjectPattern: string;
    };
    createdAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsMembersListParams".
 */
export interface PlatformOrganizationsMembersListParams {
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsMembersListResult".
 */
export interface PlatformOrganizationsMembersListResult {
  members: {
    id: string;
    userId: string;
    name: string;
    email: string;
    role: "member" | "creator" | "admin";
    /**
     * Holds an explicit membership that an admin added; removing the member removes it.
     */
    added: boolean;
    /**
     * The organization's membership policy or a directory group grants membership; only changing that policy removes it.
     */
    declared: boolean;
    createdAt: string;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsMembersPutParams".
 */
export interface PlatformOrganizationsMembersPutParams {
  userId: string;
  role?: "member" | "creator" | "admin";
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsMembersPutResult".
 */
export interface PlatformOrganizationsMembersPutResult {
  member: {
    id: string;
    userId: string;
    name: string;
    email: string;
    role: "member" | "creator" | "admin";
    /**
     * Holds an explicit membership that an admin added; removing the member removes it.
     */
    added: boolean;
    /**
     * The organization's membership policy or a directory group grants membership; only changing that policy removes it.
     */
    declared: boolean;
    createdAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsMembersDeleteParams".
 */
export interface PlatformOrganizationsMembersDeleteParams {
  organizationId: string;
  userId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsMembersDeleteResult".
 */
export interface PlatformOrganizationsMembersDeleteResult {
  ok: true;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsServiceUsersListParams".
 */
export interface PlatformOrganizationsServiceUsersListParams {
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsServiceUsersListResult".
 */
export interface PlatformOrganizationsServiceUsersListResult {
  serviceUsers: {
    id: string;
    organizationId: string;
    name: string;
    enabled: boolean;
    role: "member" | "creator" | "admin";
    createdAt: string;
    federatedCredentials?: {
      issuer: string;
      subject: string;
      serviceAccountUid?: string | null;
      restrictions?: {
        /**
         * @maxItems 1000
         */
        organizationIds?: string[];
        /**
         * @maxItems 1000
         */
        universeIds?: string[];
        /**
         * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
         *
         * @maxItems 1000
         */
        operations?: string[];
        readOnly?: boolean;
        allowUniverseCreation?: boolean;
        /**
         * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
         */
        allowServiceUserKeys?: boolean;
      };
    }[];
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsServiceUsersCreateParams".
 */
export interface PlatformOrganizationsServiceUsersCreateParams {
  name: string;
  role?: "member" | "creator" | "admin";
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsServiceUsersCreateResult".
 */
export interface PlatformOrganizationsServiceUsersCreateResult {
  serviceUser: {
    id: string;
    organizationId: string;
    name: string;
    enabled: boolean;
    role: "member" | "creator" | "admin";
    createdAt: string;
    federatedCredentials?: {
      issuer: string;
      subject: string;
      serviceAccountUid?: string | null;
      restrictions?: {
        /**
         * @maxItems 1000
         */
        organizationIds?: string[];
        /**
         * @maxItems 1000
         */
        universeIds?: string[];
        /**
         * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
         *
         * @maxItems 1000
         */
        operations?: string[];
        readOnly?: boolean;
        allowUniverseCreation?: boolean;
        /**
         * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
         */
        allowServiceUserKeys?: boolean;
      };
    }[];
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsServiceUsersUpdateParams".
 */
export interface PlatformOrganizationsServiceUsersUpdateParams {
  name?: string;
  enabled?: boolean;
  role?: "member" | "creator" | "admin";
  organizationId: string;
  serviceUserId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformOrganizationsServiceUsersUpdateResult".
 */
export interface PlatformOrganizationsServiceUsersUpdateResult {
  serviceUser: {
    id: string;
    organizationId: string;
    name: string;
    enabled: boolean;
    role: "member" | "creator" | "admin";
    createdAt: string;
    federatedCredentials?: {
      issuer: string;
      subject: string;
      serviceAccountUid?: string | null;
      restrictions?: {
        /**
         * @maxItems 1000
         */
        organizationIds?: string[];
        /**
         * @maxItems 1000
         */
        universeIds?: string[];
        /**
         * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
         *
         * @maxItems 1000
         */
        operations?: string[];
        readOnly?: boolean;
        allowUniverseCreation?: boolean;
        /**
         * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
         */
        allowServiceUserKeys?: boolean;
      };
    }[];
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersFederatedCredentialsListParams".
 */
export interface PlatformServiceUsersFederatedCredentialsListParams {
  organizationId: string;
  serviceUserId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersFederatedCredentialsListResult".
 */
export interface PlatformServiceUsersFederatedCredentialsListResult {
  credentials: {
    issuer: string;
    subject: string;
    serviceAccountUid?: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
    id: string;
    lastUsedAt: string | null;
  }[];
  issuers: string[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersFederatedCredentialsPutParams".
 */
export interface PlatformServiceUsersFederatedCredentialsPutParams {
  issuer: string;
  subject: string;
  serviceAccountUid?: string | null;
  restrictions?: {
    /**
     * @maxItems 1000
     */
    organizationIds?: string[];
    /**
     * @maxItems 1000
     */
    universeIds?: string[];
    /**
     * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
     *
     * @maxItems 1000
     */
    operations?: string[];
    readOnly?: boolean;
    allowUniverseCreation?: boolean;
    /**
     * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
     */
    allowServiceUserKeys?: boolean;
  };
  organizationId: string;
  serviceUserId: string;
  createOnly?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersFederatedCredentialsPutResult".
 */
export interface PlatformServiceUsersFederatedCredentialsPutResult {
  credential: {
    issuer: string;
    subject: string;
    serviceAccountUid?: string | null;
    restrictions: {
      /**
       * @maxItems 1000
       */
      organizationIds?: string[];
      /**
       * @maxItems 1000
       */
      universeIds?: string[];
      /**
       * Operation IDs the key may perform; absent allows every operation. Include `applications/access` to open private applications.
       *
       * @maxItems 1000
       */
      operations?: string[];
      readOnly?: boolean;
      allowUniverseCreation?: boolean;
      /**
       * Lets this key declare service-user keys with supplied secrets in organizations where its principal manages service users. Off by default: keys otherwise never create keys.
       */
      allowServiceUserKeys?: boolean;
    };
    id: string;
    lastUsedAt: string | null;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersFederatedCredentialsDeleteParams".
 */
export interface PlatformServiceUsersFederatedCredentialsDeleteParams {
  organizationId: string;
  serviceUserId: string;
  credentialId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformServiceUsersFederatedCredentialsDeleteResult".
 */
export interface PlatformServiceUsersFederatedCredentialsDeleteResult {
  ok: true;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesAdoptParams".
 */
export interface PlatformUniversesAdoptParams {
  lightspeedUniverseId: string;
  name: string;
  initialOwner: {
    kind: "user" | "serviceUser";
    id: string;
  };
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesAdoptResult".
 */
export interface PlatformUniversesAdoptResult {
  universe: {
    id: string;
    organizationId: string;
    lightspeedUniverseId: string;
    name: string;
    handle: string;
    role: "viewer" | "contributor" | "operator" | "owner";
    organizationRole: ("member" | "creator" | "admin") | null;
    status: "provisioning" | "active" | "archived" | "deleting";
    protected: boolean;
    expiresAtMs: number | null;
    createdBy: string | null;
    features: {
      [k: string]: boolean;
    };
    icon: string;
    iconColor: string;
    runtimeConfiguration: {
      [k: string]: unknown;
    };
    createdAt: string;
    updatedAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesCreateParams".
 */
export interface PlatformUniversesCreateParams {
  universeId?: string;
  name: string;
  handle?: string;
  initialOwner?: {
    kind: "user" | "serviceUser";
    id: string;
  };
  metadata?: {
    [k: string]: string;
  };
  protected?: boolean;
  expiresAtMs?: number | null;
  organizationId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesCreateResult".
 */
export interface PlatformUniversesCreateResult {
  universe: {
    id: string;
    organizationId: string;
    lightspeedUniverseId: string;
    name: string;
    handle: string;
    role: "viewer" | "contributor" | "operator" | "owner";
    organizationRole: ("member" | "creator" | "admin") | null;
    status: "provisioning" | "active" | "archived" | "deleting";
    protected: boolean;
    expiresAtMs: number | null;
    createdBy: string | null;
    features: {
      [k: string]: boolean;
    };
    icon: string;
    iconColor: string;
    runtimeConfiguration: {
      [k: string]: unknown;
    };
    createdAt: string;
    updatedAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesUpdateParams".
 */
export interface PlatformUniversesUpdateParams {
  name?: string;
  status?: "active" | "archived";
  metadata?: {
    [k: string]: string;
  };
  protected?: boolean;
  expiresAtMs?: number | null;
  universe: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesUpdateResult".
 */
export interface PlatformUniversesUpdateResult {
  universe: {
    id: string;
    organizationId: string;
    lightspeedUniverseId: string;
    name: string;
    handle: string;
    role: "viewer" | "contributor" | "operator" | "owner";
    organizationRole: ("member" | "creator" | "admin") | null;
    status: "provisioning" | "active" | "archived" | "deleting";
    protected: boolean;
    expiresAtMs: number | null;
    createdBy: string | null;
    features: {
      [k: string]: boolean;
    };
    icon: string;
    iconColor: string;
    runtimeConfiguration: {
      [k: string]: unknown;
    };
    createdAt: string;
    updatedAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesGrantsListParams".
 */
export interface PlatformUniversesGrantsListParams {
  universe: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesGrantsListResult".
 */
export interface PlatformUniversesGrantsListResult {
  grants: {
    id: string;
    universeId: string;
    principal: {
      kind: "user" | "serviceUser";
      id: string;
    };
    role: "viewer" | "contributor" | "operator" | "owner";
    name: string;
    active: boolean;
    createdAt: string;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesGrantsPutParams".
 */
export interface PlatformUniversesGrantsPutParams {
  principal: {
    kind: "user" | "serviceUser";
    id: string;
  };
  role: "viewer" | "contributor" | "operator" | "owner";
  universe: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesGrantsPutResult".
 */
export interface PlatformUniversesGrantsPutResult {
  grant: {
    id: string;
    universeId: string;
    principal: {
      kind: "user" | "serviceUser";
      id: string;
    };
    role: "viewer" | "contributor" | "operator" | "owner";
    name: string;
    active: boolean;
    createdAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesGrantsDeleteParams".
 */
export interface PlatformUniversesGrantsDeleteParams {
  universe: string;
  grantId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesGrantsDeleteResult".
 */
export interface PlatformUniversesGrantsDeleteResult {
  ok: true;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesReadParams".
 */
export interface PlatformUniversesReadParams {
  universe: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesReadResult".
 */
export interface PlatformUniversesReadResult {
  universe: {
    id: string;
    organizationId: string;
    lightspeedUniverseId: string;
    name: string;
    handle: string;
    role: "viewer" | "contributor" | "operator" | "owner";
    organizationRole: ("member" | "creator" | "admin") | null;
    status: "provisioning" | "active" | "archived" | "deleting";
    protected: boolean;
    expiresAtMs: number | null;
    createdBy: string | null;
    features: {
      [k: string]: boolean;
    };
    icon: string;
    iconColor: string;
    runtimeConfiguration: {
      [k: string]: unknown;
    };
    createdAt: string;
    updatedAt: string;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesAccessPolicyReadParams".
 */
export interface PlatformUniversesAccessPolicyReadParams {
  universe: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesAccessPolicyReadResult".
 */
export interface PlatformUniversesAccessPolicyReadResult {
  policy: {
    /**
     * @maxItems 1000
     */
    members?: (
      | {
          email: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
      | {
          issuer: string;
          subject: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
      | {
          /**
           * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
           */
          externalId: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
      | {
          userId: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
    )[];
    /**
     * @maxItems 1000
     */
    directoryGroupMappings?: {
      issuer: string;
      group: string;
      role: "viewer" | "contributor" | "operator" | "owner";
    }[];
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesAccessPolicyPutParams".
 */
export interface PlatformUniversesAccessPolicyPutParams {
  universe: string;
  policy: {
    /**
     * @maxItems 1000
     */
    members?: (
      | {
          email: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
      | {
          issuer: string;
          subject: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
      | {
          /**
           * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
           */
          externalId: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
      | {
          userId: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
    )[];
    /**
     * @maxItems 1000
     */
    directoryGroupMappings?: {
      issuer: string;
      group: string;
      role: "viewer" | "contributor" | "operator" | "owner";
    }[];
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesAccessPolicyPutResult".
 */
export interface PlatformUniversesAccessPolicyPutResult {
  policy: {
    /**
     * @maxItems 1000
     */
    members?: (
      | {
          email: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
      | {
          issuer: string;
          subject: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
      | {
          /**
           * Stable, case-sensitive directory reference. Use a non-reassigned identifier, not a display name.
           */
          externalId: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
      | {
          userId: string;
          role: "viewer" | "contributor" | "operator" | "owner";
        }
    )[];
    /**
     * @maxItems 1000
     */
    directoryGroupMappings?: {
      issuer: string;
      group: string;
      role: "viewer" | "contributor" | "operator" | "owner";
    }[];
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformEnvironmentProvidersRulesListParams".
 */
export interface PlatformEnvironmentProvidersRulesListParams {}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformEnvironmentProvidersRulesListResult".
 */
export interface PlatformEnvironmentProvidersRulesListResult {
  rules: {
    providerId: string;
    scope: "deployment" | "organization" | "personalOrganizations";
    mode: "required" | "offered";
    organizationId: string | null;
    organizationHandle: string | null;
  }[];
  universes: {
    universeId: string;
    handle: string;
    providerIds: string[];
    sync: {
      status: "pending" | "synced" | "failed";
      error: string | null;
    };
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformEnvironmentProvidersRulesReadParams".
 */
export interface PlatformEnvironmentProvidersRulesReadParams {
  providerId: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformEnvironmentProvidersRulesReadResult".
 */
export interface PlatformEnvironmentProvidersRulesReadResult {
  providerId: string;
  rules: {
    providerId: string;
    scope: "deployment" | "organization" | "personalOrganizations";
    mode: "required" | "offered";
    organizationId: string | null;
    organizationHandle: string | null;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformEnvironmentProvidersRulesPutParams".
 */
export interface PlatformEnvironmentProvidersRulesPutParams {
  providerId: string;
  /**
   * @maxItems 50
   */
  rules: {
    scope: "deployment" | "organization" | "personalOrganizations";
    /**
     * Organization id or handle; required for, and only for, the organization scope.
     */
    organization?: string;
    mode: "required" | "offered";
  }[];
  /**
   * Compute the result and the universes it would change without writing anything.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformEnvironmentProvidersRulesPutResult".
 */
export interface PlatformEnvironmentProvidersRulesPutResult {
  providerId: string;
  rules: {
    providerId: string;
    scope: "deployment" | "organization" | "personalOrganizations";
    mode: "required" | "offered";
    organizationId: string | null;
    organizationHandle: string | null;
  }[];
  changes: {
    universeId: string;
    handle: string;
    organizationId: string;
    before: string[];
    after: string[];
    /**
     * Existing environments affected by revocation, or null if the inventory is unavailable.
     */
    affectedEnvironments: number | null;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesEnvironmentProvidersReadParams".
 */
export interface PlatformUniversesEnvironmentProvidersReadParams {
  universe: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesEnvironmentProvidersReadResult".
 */
export interface PlatformUniversesEnvironmentProvidersReadResult {
  providers: {
    providerId: string;
    displayName: string | null;
    scope: "deployment" | "organization" | "personalOrganizations";
    mode: "required" | "offered";
    chosen: boolean;
    attached: boolean;
  }[];
  sync: {
    status: "pending" | "synced" | "failed";
    error: string | null;
  };
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesEnvironmentProvidersPutParams".
 */
export interface PlatformUniversesEnvironmentProvidersPutParams {
  universe: string;
  /**
   * The offered providers chosen by this universe's Owner.
   */
  providerIds: string[];
  /**
   * Compute the result and the universes it would change without writing anything.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesEnvironmentProvidersPutResult".
 */
export interface PlatformUniversesEnvironmentProvidersPutResult {
  providers: {
    providerId: string;
    displayName: string | null;
    scope: "deployment" | "organization" | "personalOrganizations";
    mode: "required" | "offered";
    chosen: boolean;
    attached: boolean;
  }[];
  sync: {
    status: "pending" | "synced" | "failed";
    error: string | null;
  };
  changes: {
    universeId: string;
    handle: string;
    organizationId: string;
    before: string[];
    after: string[];
    /**
     * Existing environments affected by revocation, or null if the inventory is unavailable.
     */
    affectedEnvironments: number | null;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformVaultsRulesListParams".
 */
export interface PlatformVaultsRulesListParams {}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformVaultsRulesListResult".
 */
export interface PlatformVaultsRulesListResult {
  rules: {
    vaultId: string;
    scope: "deployment" | "organization" | "personalOrganizations";
    organizationId: string | null;
    organizationHandle: string | null;
    mode: "required" | "offered";
    position: number;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformVaultsRulesReadParams".
 */
export interface PlatformVaultsRulesReadParams {
  /**
   * Shared vault id or handle
   */
  vault: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformVaultsRulesReadResult".
 */
export interface PlatformVaultsRulesReadResult {
  vaultId: string;
  rules: {
    vaultId: string;
    scope: "deployment" | "organization" | "personalOrganizations";
    organizationId: string | null;
    organizationHandle: string | null;
    mode: "required" | "offered";
    position: number;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformVaultsRulesPutParams".
 */
export interface PlatformVaultsRulesPutParams {
  /**
   * Shared vault id or handle
   */
  vault: string;
  /**
   * Every rule of the vault; an empty list removes them all.
   *
   * @maxItems 50
   */
  rules: {
    scope: "deployment" | "organization" | "personalOrganizations";
    /**
     * Organization id or handle; required for, and only for, the organization scope.
     */
    organization?: string;
    mode: "required" | "offered";
    /**
     * Orders required vaults within one scope; lower first. Default 0.
     */
    position?: number;
  }[];
  /**
   * Compute the result and the universes it would change without writing anything.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformVaultsRulesPutResult".
 */
export interface PlatformVaultsRulesPutResult {
  vaultId: string;
  rules: {
    vaultId: string;
    scope: "deployment" | "organization" | "personalOrganizations";
    organizationId: string | null;
    organizationHandle: string | null;
    mode: "required" | "offered";
    position: number;
  }[];
  /**
   * The universes whose shared vaults change.
   */
  changes: {
    /**
     * Platform universe id
     */
    universeId: string;
    handle: string;
    organizationId: string;
    /**
     * Shared vault ids before, in lookup order
     */
    before: string[];
    /**
     * Shared vault ids after, in lookup order
     */
    after: string[];
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesVaultsReadParams".
 */
export interface PlatformUniversesVaultsReadParams {
  universe: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesVaultsReadResult".
 */
export interface PlatformUniversesVaultsReadResult {
  /**
   * Attached vaults in lookup order, then offered vaults not chosen, by handle.
   */
  vaults: {
    vaultId: string;
    handle: string;
    displayName: string | null;
    mode: "required" | "offered";
    scope: "deployment" | "organization" | "personalOrganizations";
    /**
     * For an offered vault: whether the universe chose it. Always false for a required vault.
     */
    chosen: boolean;
    /**
     * Whether the vault is in the universe's list.
     */
    attached: boolean;
    /**
     * 1-based place in the universe's shared vaults, or null when not attached.
     */
    position: number | null;
    /**
     * The templates installed in the universe that list the vault, in link order. A vault attached only because of them is attached but not chosen.
     */
    templates: {
      templateId: string;
      handle: string;
      displayName: string | null;
    }[];
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesVaultsPutParams".
 */
export interface PlatformUniversesVaultsPutParams {
  universe: string;
  /**
   * The chosen offered vaults, by id or handle, in lookup order.
   *
   * @maxItems 7
   */
  vaults:
    | []
    | [string]
    | [string, string]
    | [string, string, string]
    | [string, string, string, string]
    | [string, string, string, string, string]
    | [string, string, string, string, string, string]
    | [string, string, string, string, string, string, string];
  /**
   * Compute the result and the universes it would change without writing anything.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesVaultsPutResult".
 */
export interface PlatformUniversesVaultsPutResult {
  vaults: {
    vaultId: string;
    handle: string;
    displayName: string | null;
    mode: "required" | "offered";
    scope: "deployment" | "organization" | "personalOrganizations";
    /**
     * For an offered vault: whether the universe chose it. Always false for a required vault.
     */
    chosen: boolean;
    /**
     * Whether the vault is in the universe's list.
     */
    attached: boolean;
    /**
     * 1-based place in the universe's shared vaults, or null when not attached.
     */
    position: number | null;
    /**
     * The templates installed in the universe that list the vault, in link order. A vault attached only because of them is attached but not chosen.
     */
    templates: {
      templateId: string;
      handle: string;
      displayName: string | null;
    }[];
  }[];
  /**
   * The universes whose shared vaults change.
   */
  changes: {
    /**
     * Platform universe id
     */
    universeId: string;
    handle: string;
    organizationId: string;
    /**
     * Shared vault ids before, in lookup order
     */
    before: string[];
    /**
     * Shared vault ids after, in lookup order
     */
    after: string[];
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesListParams".
 */
export interface PlatformTemplatesListParams {
  /**
   * Only templates with this tag.
   */
  tag?: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesListResult".
 */
export interface PlatformTemplatesListResult {
  templates: {
    id: string;
    handle: string;
    displayName: string | null;
    description: string | null;
    tags: string[];
    metadata: {
      [k: string]: string;
    };
    contentHash: string;
    /**
     * Entries across all sections: each model default slot and each workspace counts as one; vaults do not.
     */
    entryCount: number;
    rules: {
      scope: "deployment" | "organization" | "personalOrganizations";
      organizationId: string | null;
      organizationHandle: string | null;
      mode: "required" | "offered";
      takeOver: boolean;
      starter: boolean;
    }[];
    linkCount: number;
    pendingCount: number;
    incompleteCount: number;
    /**
     * Who last changed the template: a person's or service user's name, or the name of the process that did.
     */
    updatedBy: string | null;
    updatedAt: string;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesReadParams".
 */
export interface PlatformTemplatesReadParams {
  /**
   * Template id or handle
   */
  template: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesReadResult".
 */
export interface PlatformTemplatesReadResult {
  /**
   * The template. A Platform Admin sees every rule; anyone else sees only the rules that reach a universe they can see, and no `updatedBy`.
   */
  template: {
    id: string;
    handle: string;
    displayName: string | null;
    description: string | null;
    tags: string[];
    metadata: {
      [k: string]: string;
    };
    contentHash: string;
    /**
     * Entries across all sections: each model default slot and each workspace counts as one; vaults do not.
     */
    entryCount: number;
    rules: {
      scope: "deployment" | "organization" | "personalOrganizations";
      organizationId: string | null;
      organizationHandle: string | null;
      mode: "required" | "offered";
      takeOver: boolean;
      starter: boolean;
    }[];
    linkCount: number;
    pendingCount: number;
    incompleteCount: number;
    /**
     * Who last changed the template: a person's or service user's name, or the name of the process that did.
     */
    updatedBy: string | null;
    updatedAt: string;
    content: {
      displayName?: string;
      description?: string;
      /**
       * Free labels for grouping and filtering; the Platform gives them no meaning.
       *
       * @maxItems 16
       */
      tags?:
        | []
        | [string]
        | [string, string]
        | [string, string, string]
        | [string, string, string, string]
        | [string, string, string, string, string]
        | [string, string, string, string, string, string]
        | [string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string, string, string, string, string]
        | [
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string
          ]
        | [
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string
          ]
        | [
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string
          ];
      /**
       * Facts about the template that something displays or reads, with the rules of a universe's metadata.
       */
      metadata?: {
        [k: string]: string;
      };
      /**
       * Token credentials, as a universe document's `credentials` entries, never with a secret.
       */
      credentials?: {
        [k: string]: unknown;
      }[];
      /**
       * The universe's model defaults, by slot.
       */
      modelDefaults?: {
        agentRun?: {
          providerId: string;
          apiKind: string;
          model: string;
        };
        speechToText?: {
          providerId: string;
          apiKind: string;
          model: string;
        };
      };
      /**
       * MCP servers, as a universe document's `mcpServers` entries.
       */
      mcpServers?: {
        [k: string]: unknown;
      }[];
      /**
       * Profiles, as a universe document's `profiles` entries, with includes already inlined.
       */
      profiles?: {
        [k: string]: unknown;
      }[];
      /**
       * Workspaces, owned whole, with their files inline or as a snapshot.
       */
      workspaces?: {
        workspaceId: string;
        /**
         * The workspace's name, set at every apply.
         */
        displayName?: string;
        /**
         * `managed`: `files` are the whole workspace, which is read-only, attached with `read` only, and deleted when the declaration goes. `open`: `files` seed a missing workspace once; later applies never touch its files, and it is released when the declaration goes. Default `open`.
         */
        contents?: "managed" | "open";
        /**
         * Files relative to the workspace root, each a file or a directory, given inline. No two overlap. With `managed` they are the whole workspace, and none means an empty one; with `open` they are the seed files.
         *
         * @maxItems 1000
         */
        files?: (
          | {
              path: string;
              /**
               * The file's content, as UTF-8 text without a NUL character.
               */
              content: string;
              /**
               * Whether the file is executable. Default false.
               */
              executable?: boolean;
            }
          | {
              path: string;
              /**
               * The file's content, base64 encoded.
               */
              contentBase64: string;
              /**
               * Whether the file is executable. Default false.
               */
              executable?: boolean;
            }
          | {
              path: string;
              /**
               * Every file in the directory, with paths relative to it. The folders their paths imply are created.
               *
               * @maxItems 1000
               */
              directory: (
                | {
                    path: string;
                    /**
                     * The file's content, as UTF-8 text without a NUL character.
                     */
                    content: string;
                    /**
                     * Whether the file is executable. Default false.
                     */
                    executable?: boolean;
                  }
                | {
                    path: string;
                    /**
                     * The file's content, base64 encoded.
                     */
                    contentBase64: string;
                    /**
                     * Whether the file is executable. Default false.
                     */
                    executable?: boolean;
                  }
              )[];
            }
        )[];
        /**
         * The workspace's files as one committed VFS snapshot, in place of `files`: for a template, a snapshot in the template store; for a universe document, one in the universe itself. Uploaded before the put; a dry run accepts one not uploaded yet.
         */
        snapshotRef?: string;
      }[];
      /**
       * Shared vaults, by handle or id, that the template attaches while it is installed, where a rule of the vault offers or requires it for the universe. A starter copy makes them the universe's own choices.
       *
       * @maxItems 7
       */
      vaults?:
        | []
        | [string]
        | [string, string]
        | [string, string, string]
        | [string, string, string, string]
        | [string, string, string, string, string]
        | [string, string, string, string, string, string]
        | [string, string, string, string, string, string, string];
    };
  };
  /**
   * Every link of the template; given to Platform Admins only, empty otherwise.
   */
  links: {
    /**
     * Platform universe id
     */
    universeId: string;
    universeHandle: string;
    organizationId: string;
    templateId: string;
    templateHandle: string;
    /**
     * Required by a rule, or chosen by the universe from an offered template.
     */
    mode: "required" | "offered";
    takeOver: boolean;
    /**
     * Whether the winning rule hands the template out as a copy rather than installing it.
     */
    starter: boolean;
    status: "pending" | "applied" | "incomplete" | "copied" | "removing";
    /**
     * Whether the last apply wrote the template's current content. A copy keeps the content it was made from.
     */
    upToDate: boolean;
    appliedAt: string | null;
    nextAttemptAt: string | null;
    attempts: number;
    report: {
      /**
       * The content hash this apply wrote.
       */
      hash: string;
      startedAt: string;
      finishedAt: string;
      entries: {
        kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
        resourceId: string;
        /**
         * `removed`: a resource the template no longer declares, or that an uninstall ends, was removed. `released`: an open workspace the template no longer declares, or that an uninstall ends, stays as an ordinary workspace and is no longer owned. `present`: a starter copy found the id taken and left it alone, which is not a failure.
         */
        outcome:
          "created" | "updated" | "unchanged" | "takenOver" | "skipped" | "failed" | "removed" | "released" | "present";
        /**
         * For a skipped entry: the handle of the template that owns the id, or null when a resource no template owns holds it.
         */
        heldByTemplate?: string | null;
        /**
         * Why an entry was skipped or failed, or that a resource changed outside the Platform was replaced.
         */
        message?: string;
      }[];
      /**
       * A failure that stopped the apply before its entries, such as the runtime being unreachable.
       */
      error?: string;
    } | null;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesPutParams".
 */
export interface PlatformTemplatesPutParams {
  /**
   * Template id or handle
   */
  template: string;
  /**
   * The complete document; replaces the stored one. Required to create a template.
   */
  content?: {
    displayName?: string;
    description?: string;
    /**
     * Free labels for grouping and filtering; the Platform gives them no meaning.
     *
     * @maxItems 16
     */
    tags?:
      | []
      | [string]
      | [string, string]
      | [string, string, string]
      | [string, string, string, string]
      | [string, string, string, string, string]
      | [string, string, string, string, string, string]
      | [string, string, string, string, string, string, string]
      | [string, string, string, string, string, string, string, string]
      | [string, string, string, string, string, string, string, string, string]
      | [string, string, string, string, string, string, string, string, string, string]
      | [string, string, string, string, string, string, string, string, string, string, string]
      | [string, string, string, string, string, string, string, string, string, string, string, string]
      | [string, string, string, string, string, string, string, string, string, string, string, string, string]
      | [string, string, string, string, string, string, string, string, string, string, string, string, string, string]
      | [
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string
        ]
      | [
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string,
          string
        ];
    /**
     * Facts about the template that something displays or reads, with the rules of a universe's metadata.
     */
    metadata?: {
      [k: string]: string;
    };
    /**
     * Token credentials, as a universe document's `credentials` entries, never with a secret.
     */
    credentials?: {
      [k: string]: unknown;
    }[];
    /**
     * The universe's model defaults, by slot.
     */
    modelDefaults?: {
      agentRun?: {
        providerId: string;
        apiKind: string;
        model: string;
      };
      speechToText?: {
        providerId: string;
        apiKind: string;
        model: string;
      };
    };
    /**
     * MCP servers, as a universe document's `mcpServers` entries.
     */
    mcpServers?: {
      [k: string]: unknown;
    }[];
    /**
     * Profiles, as a universe document's `profiles` entries, with includes already inlined.
     */
    profiles?: {
      [k: string]: unknown;
    }[];
    /**
     * Workspaces, owned whole, with their files inline or as a snapshot.
     */
    workspaces?: {
      workspaceId: string;
      /**
       * The workspace's name, set at every apply.
       */
      displayName?: string;
      /**
       * `managed`: `files` are the whole workspace, which is read-only, attached with `read` only, and deleted when the declaration goes. `open`: `files` seed a missing workspace once; later applies never touch its files, and it is released when the declaration goes. Default `open`.
       */
      contents?: "managed" | "open";
      /**
       * Files relative to the workspace root, each a file or a directory, given inline. No two overlap. With `managed` they are the whole workspace, and none means an empty one; with `open` they are the seed files.
       *
       * @maxItems 1000
       */
      files?: (
        | {
            path: string;
            /**
             * The file's content, as UTF-8 text without a NUL character.
             */
            content: string;
            /**
             * Whether the file is executable. Default false.
             */
            executable?: boolean;
          }
        | {
            path: string;
            /**
             * The file's content, base64 encoded.
             */
            contentBase64: string;
            /**
             * Whether the file is executable. Default false.
             */
            executable?: boolean;
          }
        | {
            path: string;
            /**
             * Every file in the directory, with paths relative to it. The folders their paths imply are created.
             *
             * @maxItems 1000
             */
            directory: (
              | {
                  path: string;
                  /**
                   * The file's content, as UTF-8 text without a NUL character.
                   */
                  content: string;
                  /**
                   * Whether the file is executable. Default false.
                   */
                  executable?: boolean;
                }
              | {
                  path: string;
                  /**
                   * The file's content, base64 encoded.
                   */
                  contentBase64: string;
                  /**
                   * Whether the file is executable. Default false.
                   */
                  executable?: boolean;
                }
            )[];
          }
      )[];
      /**
       * The workspace's files as one committed VFS snapshot, in place of `files`: for a template, a snapshot in the template store; for a universe document, one in the universe itself. Uploaded before the put; a dry run accepts one not uploaded yet.
       */
      snapshotRef?: string;
    }[];
    /**
     * Shared vaults, by handle or id, that the template attaches while it is installed, where a rule of the vault offers or requires it for the universe. A starter copy makes them the universe's own choices.
     *
     * @maxItems 7
     */
    vaults?:
      | []
      | [string]
      | [string, string]
      | [string, string, string]
      | [string, string, string, string]
      | [string, string, string, string, string]
      | [string, string, string, string, string, string]
      | [string, string, string, string, string, string, string];
  };
  /**
   * Every rule of the template; an empty list removes them all. Left out, the rules are kept. A rule switched to starter unlinks the installs it reaches; one switched from starter installs over the earlier copies.
   *
   * @maxItems 50
   */
  rules?: {
    scope: "deployment" | "organization" | "personalOrganizations";
    /**
     * Organization id or handle; required for, and only for, the organization scope.
     */
    organization?: string;
    mode: "required" | "offered";
    /**
     * Replace a resource that already holds one of the template's ids and that no template owns. Only with mode required, and never with starter. Default false.
     */
    takeOver?: boolean;
    /**
     * Hand the template out as a copy instead of installing it: the ids that are free are created once, nothing is managed afterwards, and later template changes do not arrive. A required rule copies once per universe; an offered one when the Owner adds it. Default false.
     */
    starter?: boolean;
  }[];
  /**
   * Unlink the links this change ends instead of uninstalling them: their resources stay as local, editable copies and the vaults the template attached become the universes' own choices. Default false: what the template manages is removed.
   */
  unlink?: boolean;
  /**
   * Compute the result and the universes it would change without writing anything.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesPutResult".
 */
export interface PlatformTemplatesPutResult {
  /**
   * The template as stored; for a dry run that creates, null.
   */
  template: {
    id: string;
    handle: string;
    displayName: string | null;
    description: string | null;
    tags: string[];
    metadata: {
      [k: string]: string;
    };
    contentHash: string;
    /**
     * Entries across all sections: each model default slot and each workspace counts as one; vaults do not.
     */
    entryCount: number;
    rules: {
      scope: "deployment" | "organization" | "personalOrganizations";
      organizationId: string | null;
      organizationHandle: string | null;
      mode: "required" | "offered";
      takeOver: boolean;
      starter: boolean;
    }[];
    linkCount: number;
    pendingCount: number;
    incompleteCount: number;
    /**
     * Who last changed the template: a person's or service user's name, or the name of the process that did.
     */
    updatedBy: string | null;
    updatedAt: string;
    content: {
      displayName?: string;
      description?: string;
      /**
       * Free labels for grouping and filtering; the Platform gives them no meaning.
       *
       * @maxItems 16
       */
      tags?:
        | []
        | [string]
        | [string, string]
        | [string, string, string]
        | [string, string, string, string]
        | [string, string, string, string, string]
        | [string, string, string, string, string, string]
        | [string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string, string, string, string]
        | [string, string, string, string, string, string, string, string, string, string, string, string, string]
        | [
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string
          ]
        | [
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string
          ]
        | [
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string,
            string
          ];
      /**
       * Facts about the template that something displays or reads, with the rules of a universe's metadata.
       */
      metadata?: {
        [k: string]: string;
      };
      /**
       * Token credentials, as a universe document's `credentials` entries, never with a secret.
       */
      credentials?: {
        [k: string]: unknown;
      }[];
      /**
       * The universe's model defaults, by slot.
       */
      modelDefaults?: {
        agentRun?: {
          providerId: string;
          apiKind: string;
          model: string;
        };
        speechToText?: {
          providerId: string;
          apiKind: string;
          model: string;
        };
      };
      /**
       * MCP servers, as a universe document's `mcpServers` entries.
       */
      mcpServers?: {
        [k: string]: unknown;
      }[];
      /**
       * Profiles, as a universe document's `profiles` entries, with includes already inlined.
       */
      profiles?: {
        [k: string]: unknown;
      }[];
      /**
       * Workspaces, owned whole, with their files inline or as a snapshot.
       */
      workspaces?: {
        workspaceId: string;
        /**
         * The workspace's name, set at every apply.
         */
        displayName?: string;
        /**
         * `managed`: `files` are the whole workspace, which is read-only, attached with `read` only, and deleted when the declaration goes. `open`: `files` seed a missing workspace once; later applies never touch its files, and it is released when the declaration goes. Default `open`.
         */
        contents?: "managed" | "open";
        /**
         * Files relative to the workspace root, each a file or a directory, given inline. No two overlap. With `managed` they are the whole workspace, and none means an empty one; with `open` they are the seed files.
         *
         * @maxItems 1000
         */
        files?: (
          | {
              path: string;
              /**
               * The file's content, as UTF-8 text without a NUL character.
               */
              content: string;
              /**
               * Whether the file is executable. Default false.
               */
              executable?: boolean;
            }
          | {
              path: string;
              /**
               * The file's content, base64 encoded.
               */
              contentBase64: string;
              /**
               * Whether the file is executable. Default false.
               */
              executable?: boolean;
            }
          | {
              path: string;
              /**
               * Every file in the directory, with paths relative to it. The folders their paths imply are created.
               *
               * @maxItems 1000
               */
              directory: (
                | {
                    path: string;
                    /**
                     * The file's content, as UTF-8 text without a NUL character.
                     */
                    content: string;
                    /**
                     * Whether the file is executable. Default false.
                     */
                    executable?: boolean;
                  }
                | {
                    path: string;
                    /**
                     * The file's content, base64 encoded.
                     */
                    contentBase64: string;
                    /**
                     * Whether the file is executable. Default false.
                     */
                    executable?: boolean;
                  }
              )[];
            }
        )[];
        /**
         * The workspace's files as one committed VFS snapshot, in place of `files`: for a template, a snapshot in the template store; for a universe document, one in the universe itself. Uploaded before the put; a dry run accepts one not uploaded yet.
         */
        snapshotRef?: string;
      }[];
      /**
       * Shared vaults, by handle or id, that the template attaches while it is installed, where a rule of the vault offers or requires it for the universe. A starter copy makes them the universe's own choices.
       *
       * @maxItems 7
       */
      vaults?:
        | []
        | [string]
        | [string, string]
        | [string, string, string]
        | [string, string, string, string]
        | [string, string, string, string, string]
        | [string, string, string, string, string, string]
        | [string, string, string, string, string, string, string];
    };
  } | null;
  created: boolean;
  /**
   * The universes the change reaches: links added, kept, copied, uninstalled or unlinked, and for a dry run what each entry would do, removals included, and what depends on them.
   */
  changes: {
    /**
     * Platform universe id
     */
    universeId: string;
    handle: string;
    organizationId: string;
    /**
     * Null when the template does not exist yet.
     */
    templateId: string | null;
    templateHandle: string;
    /**
     * `added` and `kept`: the template is installed. `copied`: a starter copy is made or kept. `removed`: the template is uninstalled and what it manages is removed. `unlinked`: the link ends and its resources stay as local copies.
     */
    link: "added" | "removed" | "kept" | "copied" | "unlinked";
    entries: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
      resourceId: string;
      /**
       * `remove`: a managed resource is removed. `release`: an open workspace stays as an ordinary workspace and is no longer owned. `present`: a starter copy leaves a taken id alone. `attach`: a shared vault the template lists is attached; one the universe does not get (no rule gives it, no vault has the handle, or the limit is reached) is `skip`, with `message` saying which.
       */
      action: "create" | "update" | "unchanged" | "takeOver" | "skip" | "remove" | "release" | "present" | "attach";
      heldByTemplate?: string | null;
      /**
       * For a skipped vault: why the universe does not get it.
       */
      message?: string;
    }[];
    /**
     * Local resources that use something this change removes and stop working with it: MCP servers that use a removed credential, and profiles that attach a removed server or workspace or name a removed profile as a subagent. The removal goes ahead.
     */
    dependents: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
      resourceId: string;
      dependsOn: {
        kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
        resourceId: string;
      };
    }[];
    /**
     * Shared vaults an entry refers to that the universe will not have after the change: neither the template's vaults nor the universe's provide them.
     */
    missingVaults: string[];
    /**
     * Why the universe's current state could not be read for the plan.
     */
    error?: string;
  }[];
  /**
   * Whether `changes` was cut short; `universeCount` gives the full number.
   */
  truncated: boolean;
  universeCount: number;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesDeleteParams".
 */
export interface PlatformTemplatesDeleteParams {
  /**
   * Template id or handle
   */
  template: string;
  /**
   * Unlink the links this change ends instead of uninstalling them: their resources stay as local, editable copies and the vaults the template attached become the universes' own choices. Default false: what the template manages is removed.
   */
  unlink?: boolean;
  /**
   * Compute the result and the universes it would change without writing anything.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesDeleteResult".
 */
export interface PlatformTemplatesDeleteResult {
  /**
   * The links that end. Each install is uninstalled: what the template manages is removed in the background, and the template's handle is free at once. With `unlink`, the resources stay as local copies instead. Starter copies are local already and stay.
   */
  changes: {
    /**
     * Platform universe id
     */
    universeId: string;
    handle: string;
    organizationId: string;
    /**
     * Null when the template does not exist yet.
     */
    templateId: string | null;
    templateHandle: string;
    /**
     * `added` and `kept`: the template is installed. `copied`: a starter copy is made or kept. `removed`: the template is uninstalled and what it manages is removed. `unlinked`: the link ends and its resources stay as local copies.
     */
    link: "added" | "removed" | "kept" | "copied" | "unlinked";
    entries: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
      resourceId: string;
      /**
       * `remove`: a managed resource is removed. `release`: an open workspace stays as an ordinary workspace and is no longer owned. `present`: a starter copy leaves a taken id alone. `attach`: a shared vault the template lists is attached; one the universe does not get (no rule gives it, no vault has the handle, or the limit is reached) is `skip`, with `message` saying which.
       */
      action: "create" | "update" | "unchanged" | "takeOver" | "skip" | "remove" | "release" | "present" | "attach";
      heldByTemplate?: string | null;
      /**
       * For a skipped vault: why the universe does not get it.
       */
      message?: string;
    }[];
    /**
     * Local resources that use something this change removes and stop working with it: MCP servers that use a removed credential, and profiles that attach a removed server or workspace or name a removed profile as a subagent. The removal goes ahead.
     */
    dependents: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
      resourceId: string;
      dependsOn: {
        kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
        resourceId: string;
      };
    }[];
    /**
     * Shared vaults an entry refers to that the universe will not have after the change: neither the template's vaults nor the universe's provide them.
     */
    missingVaults: string[];
    /**
     * Why the universe's current state could not be read for the plan.
     */
    error?: string;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesApplyParams".
 */
export interface PlatformTemplatesApplyParams {
  /**
   * Template id or handle
   */
  template: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformTemplatesApplyResult".
 */
export interface PlatformTemplatesApplyResult {
  /**
   * Installs set to be applied again. Starter copies are not copied again.
   */
  links: number;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesTemplatesReadParams".
 */
export interface PlatformUniversesTemplatesReadParams {
  universe: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesTemplatesReadResult".
 */
export interface PlatformUniversesTemplatesReadResult {
  /**
   * Required templates, then offered ones, by handle.
   */
  templates: {
    templateId: string;
    handle: string;
    displayName: string | null;
    description: string | null;
    tags: string[];
    metadata: {
      [k: string]: string;
    };
    mode: "required" | "offered";
    scope: "deployment" | "organization" | "personalOrganizations";
    /**
     * Required templates are always linked; an offered one when the universe chose it.
     */
    linked: boolean;
    takeOver: boolean;
    /**
     * How the template comes into this universe, from the winning rule: as a copy (starter) or installed and managed.
     */
    starter: boolean;
    /**
     * What the template declares, in apply order: each credential, model default slot, MCP server, workspace and profile, then each shared vault it lists, by handle or id.
     */
    entries: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
      resourceId: string;
    }[];
    link: {
      /**
       * Platform universe id
       */
      universeId: string;
      universeHandle: string;
      organizationId: string;
      templateId: string;
      templateHandle: string;
      /**
       * Required by a rule, or chosen by the universe from an offered template.
       */
      mode: "required" | "offered";
      takeOver: boolean;
      /**
       * Whether the winning rule hands the template out as a copy rather than installing it.
       */
      starter: boolean;
      status: "pending" | "applied" | "incomplete" | "copied" | "removing";
      /**
       * Whether the last apply wrote the template's current content. A copy keeps the content it was made from.
       */
      upToDate: boolean;
      appliedAt: string | null;
      nextAttemptAt: string | null;
      attempts: number;
      report: {
        /**
         * The content hash this apply wrote.
         */
        hash: string;
        startedAt: string;
        finishedAt: string;
        entries: {
          kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
          resourceId: string;
          /**
           * `removed`: a resource the template no longer declares, or that an uninstall ends, was removed. `released`: an open workspace the template no longer declares, or that an uninstall ends, stays as an ordinary workspace and is no longer owned. `present`: a starter copy found the id taken and left it alone, which is not a failure.
           */
          outcome:
            | "created"
            | "updated"
            | "unchanged"
            | "takenOver"
            | "skipped"
            | "failed"
            | "removed"
            | "released"
            | "present";
          /**
           * For a skipped entry: the handle of the template that owns the id, or null when a resource no template owns holds it.
           */
          heldByTemplate?: string | null;
          /**
           * Why an entry was skipped or failed, or that a resource changed outside the Platform was replaced.
           */
          message?: string;
        }[];
        /**
         * A failure that stopped the apply before its entries, such as the runtime being unreachable.
         */
        error?: string;
      } | null;
    } | null;
  }[];
  /**
   * The resources in the universe that an installed template manages; they cannot be changed in the universe.
   */
  resources: {
    kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
    resourceId: string;
    /**
     * For a workspace: whether its contents are managed or open.
     */
    contents?: "managed" | "open";
    /**
     * `template`: an installed template manages the resource. `document`: the universe document does; the template fields then name its internal install, which is shown as "the universe document".
     */
    owner: "template" | "document";
    templateId: string;
    templateHandle: string;
    templateDisplayName: string | null;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesTemplatesPutParams".
 */
export interface PlatformUniversesTemplatesPutParams {
  universe: string;
  /**
   * Every offered template the universe installs or adds as a copy. Required templates are linked anyway and are not listed. An offered template left out is uninstalled: what it manages is removed.
   *
   * @maxItems 16
   */
  templates:
    | []
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ]
    | [
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        },
        {
          /**
           * Template id or handle
           */
          template: string;
          takeOver?: boolean;
        }
      ];
  /**
   * Templates the universe chose that `templates` leaves out and that are unlinked instead of uninstalled: their resources stay as local, editable copies. Each must be chosen now and not listed in `templates`.
   *
   * @maxItems 16
   *
   * Items: Template id or handle
   */
  unlink?:
    | []
    | [string]
    | [string, string]
    | [string, string, string]
    | [string, string, string, string]
    | [string, string, string, string, string]
    | [string, string, string, string, string, string]
    | [string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string, string, string, string]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string
      ];
  /**
   * Compute the result and the universes it would change without writing anything.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesTemplatesPutResult".
 */
export interface PlatformUniversesTemplatesPutResult {
  templates: {
    templateId: string;
    handle: string;
    displayName: string | null;
    description: string | null;
    tags: string[];
    metadata: {
      [k: string]: string;
    };
    mode: "required" | "offered";
    scope: "deployment" | "organization" | "personalOrganizations";
    /**
     * Required templates are always linked; an offered one when the universe chose it.
     */
    linked: boolean;
    takeOver: boolean;
    /**
     * How the template comes into this universe, from the winning rule: as a copy (starter) or installed and managed.
     */
    starter: boolean;
    /**
     * What the template declares, in apply order: each credential, model default slot, MCP server, workspace and profile, then each shared vault it lists, by handle or id.
     */
    entries: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
      resourceId: string;
    }[];
    link: {
      /**
       * Platform universe id
       */
      universeId: string;
      universeHandle: string;
      organizationId: string;
      templateId: string;
      templateHandle: string;
      /**
       * Required by a rule, or chosen by the universe from an offered template.
       */
      mode: "required" | "offered";
      takeOver: boolean;
      /**
       * Whether the winning rule hands the template out as a copy rather than installing it.
       */
      starter: boolean;
      status: "pending" | "applied" | "incomplete" | "copied" | "removing";
      /**
       * Whether the last apply wrote the template's current content. A copy keeps the content it was made from.
       */
      upToDate: boolean;
      appliedAt: string | null;
      nextAttemptAt: string | null;
      attempts: number;
      report: {
        /**
         * The content hash this apply wrote.
         */
        hash: string;
        startedAt: string;
        finishedAt: string;
        entries: {
          kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
          resourceId: string;
          /**
           * `removed`: a resource the template no longer declares, or that an uninstall ends, was removed. `released`: an open workspace the template no longer declares, or that an uninstall ends, stays as an ordinary workspace and is no longer owned. `present`: a starter copy found the id taken and left it alone, which is not a failure.
           */
          outcome:
            | "created"
            | "updated"
            | "unchanged"
            | "takenOver"
            | "skipped"
            | "failed"
            | "removed"
            | "released"
            | "present";
          /**
           * For a skipped entry: the handle of the template that owns the id, or null when a resource no template owns holds it.
           */
          heldByTemplate?: string | null;
          /**
           * Why an entry was skipped or failed, or that a resource changed outside the Platform was replaced.
           */
          message?: string;
        }[];
        /**
         * A failure that stopped the apply before its entries, such as the runtime being unreachable.
         */
        error?: string;
      } | null;
    } | null;
  }[];
  changes: {
    /**
     * Platform universe id
     */
    universeId: string;
    handle: string;
    organizationId: string;
    /**
     * Null when the template does not exist yet.
     */
    templateId: string | null;
    templateHandle: string;
    /**
     * `added` and `kept`: the template is installed. `copied`: a starter copy is made or kept. `removed`: the template is uninstalled and what it manages is removed. `unlinked`: the link ends and its resources stay as local copies.
     */
    link: "added" | "removed" | "kept" | "copied" | "unlinked";
    entries: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
      resourceId: string;
      /**
       * `remove`: a managed resource is removed. `release`: an open workspace stays as an ordinary workspace and is no longer owned. `present`: a starter copy leaves a taken id alone. `attach`: a shared vault the template lists is attached; one the universe does not get (no rule gives it, no vault has the handle, or the limit is reached) is `skip`, with `message` saying which.
       */
      action: "create" | "update" | "unchanged" | "takeOver" | "skip" | "remove" | "release" | "present" | "attach";
      heldByTemplate?: string | null;
      /**
       * For a skipped vault: why the universe does not get it.
       */
      message?: string;
    }[];
    /**
     * Local resources that use something this change removes and stop working with it: MCP servers that use a removed credential, and profiles that attach a removed server or workspace or name a removed profile as a subagent. The removal goes ahead.
     */
    dependents: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
      resourceId: string;
      dependsOn: {
        kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
        resourceId: string;
      };
    }[];
    /**
     * Shared vaults an entry refers to that the universe will not have after the change: neither the template's vaults nor the universe's provide them.
     */
    missingVaults: string[];
    /**
     * Why the universe's current state could not be read for the plan.
     */
    error?: string;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesTemplatesApplyParams".
 */
export interface PlatformUniversesTemplatesApplyParams {
  universe: string;
  /**
   * Apply only this linked template; left out, every link. A starter that was copied is copied again, which creates only what is missing.
   */
  template?: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesTemplatesApplyResult".
 */
export interface PlatformUniversesTemplatesApplyResult {
  templates: {
    templateId: string;
    handle: string;
    displayName: string | null;
    description: string | null;
    tags: string[];
    metadata: {
      [k: string]: string;
    };
    mode: "required" | "offered";
    scope: "deployment" | "organization" | "personalOrganizations";
    /**
     * Required templates are always linked; an offered one when the universe chose it.
     */
    linked: boolean;
    takeOver: boolean;
    /**
     * How the template comes into this universe, from the winning rule: as a copy (starter) or installed and managed.
     */
    starter: boolean;
    /**
     * What the template declares, in apply order: each credential, model default slot, MCP server, workspace and profile, then each shared vault it lists, by handle or id.
     */
    entries: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
      resourceId: string;
    }[];
    link: {
      /**
       * Platform universe id
       */
      universeId: string;
      universeHandle: string;
      organizationId: string;
      templateId: string;
      templateHandle: string;
      /**
       * Required by a rule, or chosen by the universe from an offered template.
       */
      mode: "required" | "offered";
      takeOver: boolean;
      /**
       * Whether the winning rule hands the template out as a copy rather than installing it.
       */
      starter: boolean;
      status: "pending" | "applied" | "incomplete" | "copied" | "removing";
      /**
       * Whether the last apply wrote the template's current content. A copy keeps the content it was made from.
       */
      upToDate: boolean;
      appliedAt: string | null;
      nextAttemptAt: string | null;
      attempts: number;
      report: {
        /**
         * The content hash this apply wrote.
         */
        hash: string;
        startedAt: string;
        finishedAt: string;
        entries: {
          kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
          resourceId: string;
          /**
           * `removed`: a resource the template no longer declares, or that an uninstall ends, was removed. `released`: an open workspace the template no longer declares, or that an uninstall ends, stays as an ordinary workspace and is no longer owned. `present`: a starter copy found the id taken and left it alone, which is not a failure.
           */
          outcome:
            | "created"
            | "updated"
            | "unchanged"
            | "takenOver"
            | "skipped"
            | "failed"
            | "removed"
            | "released"
            | "present";
          /**
           * For a skipped entry: the handle of the template that owns the id, or null when a resource no template owns holds it.
           */
          heldByTemplate?: string | null;
          /**
           * Why an entry was skipped or failed, or that a resource changed outside the Platform was replaced.
           */
          message?: string;
        }[];
        /**
         * A failure that stopped the apply before its entries, such as the runtime being unreachable.
         */
        error?: string;
      } | null;
    } | null;
  }[];
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesDocumentReadParams".
 */
export interface PlatformUniversesDocumentReadParams {
  universe: string;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesDocumentReadResult".
 */
export interface PlatformUniversesDocumentReadResult {
  /**
   * The stored document, or null when the universe has none.
   */
  document: {
    content: {
      /**
       * Token credentials, as a universe document's `credentials` entries, never with a secret.
       */
      credentials?: {
        [k: string]: unknown;
      }[];
      /**
       * The universe's model defaults, by slot.
       */
      modelDefaults?: {
        agentRun?: {
          providerId: string;
          apiKind: string;
          model: string;
        };
        speechToText?: {
          providerId: string;
          apiKind: string;
          model: string;
        };
      };
      /**
       * MCP servers, as a universe document's `mcpServers` entries.
       */
      mcpServers?: {
        [k: string]: unknown;
      }[];
      /**
       * Profiles, as a universe document's `profiles` entries, with includes already inlined.
       */
      profiles?: {
        [k: string]: unknown;
      }[];
      /**
       * Workspaces, owned whole, with their files inline or as a snapshot.
       */
      workspaces?: {
        workspaceId: string;
        /**
         * The workspace's name, set at every apply.
         */
        displayName?: string;
        /**
         * `managed`: `files` are the whole workspace, which is read-only, attached with `read` only, and deleted when the declaration goes. `open`: `files` seed a missing workspace once; later applies never touch its files, and it is released when the declaration goes. Default `open`.
         */
        contents?: "managed" | "open";
        /**
         * Files relative to the workspace root, each a file or a directory, given inline. No two overlap. With `managed` they are the whole workspace, and none means an empty one; with `open` they are the seed files.
         *
         * @maxItems 1000
         */
        files?: (
          | {
              path: string;
              /**
               * The file's content, as UTF-8 text without a NUL character.
               */
              content: string;
              /**
               * Whether the file is executable. Default false.
               */
              executable?: boolean;
            }
          | {
              path: string;
              /**
               * The file's content, base64 encoded.
               */
              contentBase64: string;
              /**
               * Whether the file is executable. Default false.
               */
              executable?: boolean;
            }
          | {
              path: string;
              /**
               * Every file in the directory, with paths relative to it. The folders their paths imply are created.
               *
               * @maxItems 1000
               */
              directory: (
                | {
                    path: string;
                    /**
                     * The file's content, as UTF-8 text without a NUL character.
                     */
                    content: string;
                    /**
                     * Whether the file is executable. Default false.
                     */
                    executable?: boolean;
                  }
                | {
                    path: string;
                    /**
                     * The file's content, base64 encoded.
                     */
                    contentBase64: string;
                    /**
                     * Whether the file is executable. Default false.
                     */
                    executable?: boolean;
                  }
              )[];
            }
        )[];
        /**
         * The workspace's files as one committed VFS snapshot, in place of `files`: for a template, a snapshot in the template store; for a universe document, one in the universe itself. Uploaded before the put; a dry run accepts one not uploaded yet.
         */
        snapshotRef?: string;
      }[];
    };
    /**
     * Whether the document is a starter: copied once, creating only what is missing, and managing nothing afterwards.
     */
    starter: boolean;
    contentHash: string;
    updatedAt: string;
  } | null;
  /**
   * The document's install: its status and last report.
   */
  link: {
    /**
     * Platform universe id
     */
    universeId: string;
    universeHandle: string;
    organizationId: string;
    templateId: string;
    templateHandle: string;
    /**
     * Required by a rule, or chosen by the universe from an offered template.
     */
    mode: "required" | "offered";
    takeOver: boolean;
    /**
     * Whether the winning rule hands the template out as a copy rather than installing it.
     */
    starter: boolean;
    status: "pending" | "applied" | "incomplete" | "copied" | "removing";
    /**
     * Whether the last apply wrote the template's current content. A copy keeps the content it was made from.
     */
    upToDate: boolean;
    appliedAt: string | null;
    nextAttemptAt: string | null;
    attempts: number;
    report: {
      /**
       * The content hash this apply wrote.
       */
      hash: string;
      startedAt: string;
      finishedAt: string;
      entries: {
        kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
        resourceId: string;
        /**
         * `removed`: a resource the template no longer declares, or that an uninstall ends, was removed. `released`: an open workspace the template no longer declares, or that an uninstall ends, stays as an ordinary workspace and is no longer owned. `present`: a starter copy found the id taken and left it alone, which is not a failure.
         */
        outcome:
          "created" | "updated" | "unchanged" | "takenOver" | "skipped" | "failed" | "removed" | "released" | "present";
        /**
         * For a skipped entry: the handle of the template that owns the id, or null when a resource no template owns holds it.
         */
        heldByTemplate?: string | null;
        /**
         * Why an entry was skipped or failed, or that a resource changed outside the Platform was replaced.
         */
        message?: string;
      }[];
      /**
       * A failure that stopped the apply before its entries, such as the runtime being unreachable.
       */
      error?: string;
    } | null;
  } | null;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesDocumentPutParams".
 */
export interface PlatformUniversesDocumentPutParams {
  universe: string;
  /**
   * The document's managed sections; replaces the stored ones. A section left out is released: its resources stay and are no longer managed.
   */
  content: {
    /**
     * Token credentials, as a universe document's `credentials` entries, never with a secret.
     */
    credentials?: {
      [k: string]: unknown;
    }[];
    /**
     * The universe's model defaults, by slot.
     */
    modelDefaults?: {
      agentRun?: {
        providerId: string;
        apiKind: string;
        model: string;
      };
      speechToText?: {
        providerId: string;
        apiKind: string;
        model: string;
      };
    };
    /**
     * MCP servers, as a universe document's `mcpServers` entries.
     */
    mcpServers?: {
      [k: string]: unknown;
    }[];
    /**
     * Profiles, as a universe document's `profiles` entries, with includes already inlined.
     */
    profiles?: {
      [k: string]: unknown;
    }[];
    /**
     * Workspaces, owned whole, with their files inline or as a snapshot.
     */
    workspaces?: {
      workspaceId: string;
      /**
       * The workspace's name, set at every apply.
       */
      displayName?: string;
      /**
       * `managed`: `files` are the whole workspace, which is read-only, attached with `read` only, and deleted when the declaration goes. `open`: `files` seed a missing workspace once; later applies never touch its files, and it is released when the declaration goes. Default `open`.
       */
      contents?: "managed" | "open";
      /**
       * Files relative to the workspace root, each a file or a directory, given inline. No two overlap. With `managed` they are the whole workspace, and none means an empty one; with `open` they are the seed files.
       *
       * @maxItems 1000
       */
      files?: (
        | {
            path: string;
            /**
             * The file's content, as UTF-8 text without a NUL character.
             */
            content: string;
            /**
             * Whether the file is executable. Default false.
             */
            executable?: boolean;
          }
        | {
            path: string;
            /**
             * The file's content, base64 encoded.
             */
            contentBase64: string;
            /**
             * Whether the file is executable. Default false.
             */
            executable?: boolean;
          }
        | {
            path: string;
            /**
             * Every file in the directory, with paths relative to it. The folders their paths imply are created.
             *
             * @maxItems 1000
             */
            directory: (
              | {
                  path: string;
                  /**
                   * The file's content, as UTF-8 text without a NUL character.
                   */
                  content: string;
                  /**
                   * Whether the file is executable. Default false.
                   */
                  executable?: boolean;
                }
              | {
                  path: string;
                  /**
                   * The file's content, base64 encoded.
                   */
                  contentBase64: string;
                  /**
                   * Whether the file is executable. Default false.
                   */
                  executable?: boolean;
                }
            )[];
          }
      )[];
      /**
       * The workspace's files as one committed VFS snapshot, in place of `files`: for a template, a snapshot in the template store; for a universe document, one in the universe itself. Uploaded before the put; a dry run accepts one not uploaded yet.
       */
      snapshotRef?: string;
    }[];
  };
  /**
   * Copy the document once instead of managing it: what is missing is created and nothing is locked. Applying again creates only what is still missing. Default false.
   */
  starter?: boolean;
  /**
   * Apply only this step: `credentials` writes the credentials and removes nothing; `rest` writes the other sections, then removes dropped entries and releases sections left out. Left out, the whole document is applied.
   */
  stage?: "credentials" | "rest";
  /**
   * Compute the result and the universes it would change without writing anything.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesDocumentPutResult".
 */
export interface PlatformUniversesDocumentPutResult {
  /**
   * What the apply does in the universe, entry by entry, with removals and their dependents.
   */
  plan: {
    /**
     * Platform universe id
     */
    universeId: string;
    handle: string;
    organizationId: string;
    /**
     * Null when the template does not exist yet.
     */
    templateId: string | null;
    templateHandle: string;
    /**
     * `added` and `kept`: the template is installed. `copied`: a starter copy is made or kept. `removed`: the template is uninstalled and what it manages is removed. `unlinked`: the link ends and its resources stay as local copies.
     */
    link: "added" | "removed" | "kept" | "copied" | "unlinked";
    entries: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
      resourceId: string;
      /**
       * `remove`: a managed resource is removed. `release`: an open workspace stays as an ordinary workspace and is no longer owned. `present`: a starter copy leaves a taken id alone. `attach`: a shared vault the template lists is attached; one the universe does not get (no rule gives it, no vault has the handle, or the limit is reached) is `skip`, with `message` saying which.
       */
      action: "create" | "update" | "unchanged" | "takeOver" | "skip" | "remove" | "release" | "present" | "attach";
      heldByTemplate?: string | null;
      /**
       * For a skipped vault: why the universe does not get it.
       */
      message?: string;
    }[];
    /**
     * Local resources that use something this change removes and stop working with it: MCP servers that use a removed credential, and profiles that attach a removed server or workspace or name a removed profile as a subagent. The removal goes ahead.
     */
    dependents: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
      resourceId: string;
      dependsOn: {
        kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
        resourceId: string;
      };
    }[];
    /**
     * Shared vaults an entry refers to that the universe will not have after the change: neither the template's vaults nor the universe's provide them.
     */
    missingVaults: string[];
    /**
     * Why the universe's current state could not be read for the plan.
     */
    error?: string;
  };
  /**
   * The document's install after the apply, with its report; for a dry run, the install as it stands, or null when there is none.
   */
  link: {
    /**
     * Platform universe id
     */
    universeId: string;
    universeHandle: string;
    organizationId: string;
    templateId: string;
    templateHandle: string;
    /**
     * Required by a rule, or chosen by the universe from an offered template.
     */
    mode: "required" | "offered";
    takeOver: boolean;
    /**
     * Whether the winning rule hands the template out as a copy rather than installing it.
     */
    starter: boolean;
    status: "pending" | "applied" | "incomplete" | "copied" | "removing";
    /**
     * Whether the last apply wrote the template's current content. A copy keeps the content it was made from.
     */
    upToDate: boolean;
    appliedAt: string | null;
    nextAttemptAt: string | null;
    attempts: number;
    report: {
      /**
       * The content hash this apply wrote.
       */
      hash: string;
      startedAt: string;
      finishedAt: string;
      entries: {
        kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
        resourceId: string;
        /**
         * `removed`: a resource the template no longer declares, or that an uninstall ends, was removed. `released`: an open workspace the template no longer declares, or that an uninstall ends, stays as an ordinary workspace and is no longer owned. `present`: a starter copy found the id taken and left it alone, which is not a failure.
         */
        outcome:
          "created" | "updated" | "unchanged" | "takenOver" | "skipped" | "failed" | "removed" | "released" | "present";
        /**
         * For a skipped entry: the handle of the template that owns the id, or null when a resource no template owns holds it.
         */
        heldByTemplate?: string | null;
        /**
         * Why an entry was skipped or failed, or that a resource changed outside the Platform was replaced.
         */
        message?: string;
      }[];
      /**
       * A failure that stopped the apply before its entries, such as the runtime being unreachable.
       */
      error?: string;
    } | null;
  } | null;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesDocumentDeleteParams".
 */
export interface PlatformUniversesDocumentDeleteParams {
  universe: string;
  /**
   * End the install and keep its resources as local, editable copies. Default false: what the document manages is removed in the background.
   */
  unlink?: boolean;
  /**
   * Compute the result and the universes it would change without writing anything.
   */
  dryRun?: boolean;
}
/**
 * This interface was referenced by `PlatformApi`'s JSON-Schema
 * via the `definition` "PlatformUniversesDocumentDeleteResult".
 */
export interface PlatformUniversesDocumentDeleteResult {
  /**
   * What ending the install does: `removed` when it uninstalls, `unlinked` when it keeps the resources. A universe without a document is not found.
   */
  plan: {
    /**
     * Platform universe id
     */
    universeId: string;
    handle: string;
    organizationId: string;
    /**
     * Null when the template does not exist yet.
     */
    templateId: string | null;
    templateHandle: string;
    /**
     * `added` and `kept`: the template is installed. `copied`: a starter copy is made or kept. `removed`: the template is uninstalled and what it manages is removed. `unlinked`: the link ends and its resources stay as local copies.
     */
    link: "added" | "removed" | "kept" | "copied" | "unlinked";
    entries: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace" | "vault";
      resourceId: string;
      /**
       * `remove`: a managed resource is removed. `release`: an open workspace stays as an ordinary workspace and is no longer owned. `present`: a starter copy leaves a taken id alone. `attach`: a shared vault the template lists is attached; one the universe does not get (no rule gives it, no vault has the handle, or the limit is reached) is `skip`, with `message` saying which.
       */
      action: "create" | "update" | "unchanged" | "takeOver" | "skip" | "remove" | "release" | "present" | "attach";
      heldByTemplate?: string | null;
      /**
       * For a skipped vault: why the universe does not get it.
       */
      message?: string;
    }[];
    /**
     * Local resources that use something this change removes and stop working with it: MCP servers that use a removed credential, and profiles that attach a removed server or workspace or name a removed profile as a subagent. The removal goes ahead.
     */
    dependents: {
      kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
      resourceId: string;
      dependsOn: {
        kind: "credential" | "modelDefault" | "mcpServer" | "profile" | "workspace";
        resourceId: string;
      };
    }[];
    /**
     * Shared vaults an entry refers to that the universe will not have after the change: neither the template's vaults nor the universe's provide them.
     */
    missingVaults: string[];
    /**
     * Why the universe's current state could not be read for the plan.
     */
    error?: string;
  };
}
