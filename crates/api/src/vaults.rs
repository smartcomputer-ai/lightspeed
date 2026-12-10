//! Vault API contract: shared vaults, a universe's vault list, and the
//! methods that manage what a vault holds.
//!
//! A vault holds credentials and model providers. Every universe has its own
//! vault, with the universe's id. A shared vault stands alone under a
//! deployment-unique handle and is given to universes through their ordered
//! vault list. Creating shared vaults and attaching them are deployment
//! methods; a universe reads its list with `vaults/list`.
//!
//! The contents of every vault are managed through one set of methods
//! addressed at `/vaults/{vault}`: `credentials/*` and `providers/*` (with
//! the installations of GitHub Apps). The `vault` names a universe's own vault by the universe's id, or a shared
//! vault by its UUID or handle. Universe handles do not address vaults.
//!
//! A shared vault holds model providers with an API key or an endpoint,
//! GitHub Apps and credentials. Leasing stays with a universe's own vault.
//!
//! Vault methods form their own scope ([`MethodScope::Vault`]) and service
//! trait. The access targets they publish are metadata for external gates;
//! the runtime does not apply them as caller permissions. On a universe's own
//! vault a gate applies the universe action of [`VaultAction::on_own_vault`].

use super::*;

pub const METHOD_CREDENTIALS_CREATE: &str = "credentials/create";
pub const METHOD_CREDENTIALS_READ: &str = "credentials/read";
pub const METHOD_CREDENTIALS_LIST: &str = "credentials/list";
pub const METHOD_CREDENTIALS_PUT: &str = "credentials/put";
pub const METHOD_CREDENTIALS_REVOKE: &str = "credentials/revoke";
pub const METHOD_PROVIDERS_CREATE: &str = "providers/create";
pub const METHOD_PROVIDERS_PUT: &str = "providers/put";
pub const METHOD_PROVIDERS_READ: &str = "providers/read";
pub const METHOD_PROVIDERS_LIST: &str = "providers/list";
pub const METHOD_PROVIDERS_DELETE: &str = "providers/delete";
pub const METHOD_PROVIDERS_INSTALLATIONS_LIST: &str = "providers/installations/list";
pub const METHOD_PROVIDERS_INSTALLATIONS_CONNECT: &str = "providers/installations/connect";

/// What a vault method does to the vault it addresses, for gates built on
/// this contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum VaultAction {
    /// Read non-secret metadata of the vault's contents.
    Read,
    /// Change the vault's contents, or use a stored secret to reach a
    /// provider on the vault's behalf.
    Configure,
}

impl VaultAction {
    /// The universe action a vault method needs on a universe's own vault:
    /// reading is reading the universe, and configuring is configuring its
    /// resources.
    pub const fn on_own_vault(self) -> UniverseAction {
        match self {
            Self::Read => UniverseAction::Read,
            Self::Configure => UniverseAction::ConfigureResource,
        }
    }
}

// ── Shared vaults (deployment methods) ──────────────────────────────────────

/// A shared vault. Values are never part of a view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VaultView {
    pub vault_id: String,
    /// The vault's deployment-unique name. Requests may address the vault
    /// by it wherever they may by UUID.
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    /// How many universes have the vault in their list.
    pub universes: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentVaultCreateParams {
    /// UUID for the new vault; omit it to have one allocated. It must not
    /// be a universe's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_id: Option<String>,
    /// The vault's handle: 1-63 lowercase letters, digits and hyphens,
    /// starting and ending with a letter or digit, and not in the form of a
    /// UUID. Unique among vaults.
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// At most 32 string entries; keys up to 64 bytes, values up to 256 bytes.
    /// Caller keys cannot start with lightspeed. Nothing in the runtime acts
    /// on them.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentVaultCreateResponse {
    pub vault: VaultView,
    /// False when a vault with the handle already existed (create is
    /// idempotent by handle).
    pub created: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentVaultListParams {
    /// Return vaults containing every supplied key/value pair.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentVaultListResponse {
    #[serde(default)]
    pub vaults: Vec<VaultView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentVaultReadParams {
    /// The shared vault's UUID or handle.
    pub vault: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentVaultReadResponse {
    pub vault: VaultView,
}

/// Change a shared vault's settings. Absent fields keep their values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentVaultPutParams {
    /// The shared vault's UUID or current handle.
    pub vault: String,
    /// A new handle, in the same format as at creation. The previous one is
    /// released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Replaces the complete map; bounded as at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentVaultDeleteParams {
    /// The shared vault's UUID or handle.
    pub vault: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentVaultDeleteResponse {
    pub vault_id: String,
    /// Whether this request deleted the vault. False when it was already
    /// gone.
    pub deleted: bool,
}

// ── A universe's vault list ─────────────────────────────────────────────────

/// One entry of a universe's vault list, with the non-secret metadata of
/// what the vault holds. Values are never part of a view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UniverseVaultView {
    pub vault_id: String,
    /// Lookup order: the universe's own vault is 0, its shared vaults
    /// follow from 1.
    pub position: u32,
    /// The universe's own vault, whose id is the universe's.
    pub own: bool,
    /// A shared vault's handle; absent for the universe's own vault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The vault's credentials.
    #[serde(default)]
    pub credentials: Vec<CredentialView>,
    /// The vault's model providers and GitHub Apps.
    #[serde(default)]
    pub providers: Vec<CredentialProviderView>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UniverseVaultListParams {}

/// A universe's vaults in lookup order, its own first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UniverseVaultListResponse {
    #[serde(default)]
    pub vaults: Vec<UniverseVaultView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentUniverseVaultsPutParams {
    /// The universe's UUID or handle.
    pub universe: String,
    /// The shared vaults the universe uses, by UUID or handle, in lookup
    /// order after its own vault, which is never listed. At most seven,
    /// each once. An empty list detaches every shared vault.
    #[serde(default)]
    pub vaults: Vec<String>,
}

// ── Vault contents ──────────────────────────────────────────────────────────

fn vaults_unavailable<T>() -> Result<T, AgentApiError> {
    Err(AgentApiError::internal("vaults are unavailable"))
}

/// Service for the methods that manage a vault's contents. Every method
/// defaults to an error, so a host without vaults implements none.
#[async_trait]
pub trait VaultApiService: Send + Sync {
    async fn create_credential(
        &self,
        _params: CredentialCreateParams,
    ) -> Result<CredentialCreateResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn list_credentials(
        &self,
        _params: CredentialListParams,
    ) -> Result<CredentialListResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn read_credential(
        &self,
        _params: CredentialReadParams,
    ) -> Result<CredentialReadResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn put_credential(
        &self,
        _params: CredentialPutParams,
    ) -> Result<CredentialPutResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn revoke_credential(
        &self,
        _params: CredentialRevokeParams,
    ) -> Result<CredentialRevokeResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn create_credential_provider(
        &self,
        _params: CredentialProviderCreateParams,
    ) -> Result<CredentialProviderCreateResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn list_credential_providers(
        &self,
        _params: CredentialProviderListParams,
    ) -> Result<CredentialProviderListResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn read_credential_provider(
        &self,
        _params: CredentialProviderReadParams,
    ) -> Result<CredentialProviderReadResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn put_credential_provider(
        &self,
        _params: CredentialProviderPutParams,
    ) -> Result<CredentialProviderPutResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn delete_credential_provider(
        &self,
        _params: CredentialProviderDeleteParams,
    ) -> Result<CredentialProviderDeleteResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn list_provider_installations(
        &self,
        _params: ProviderInstallationListParams,
    ) -> Result<ProviderInstallationListResponse, AgentApiError> {
        vaults_unavailable()
    }

    async fn connect_provider_installation(
        &self,
        _params: ProviderInstallationConnectParams,
    ) -> Result<ProviderInstallationConnectResponse, AgentApiError> {
        vaults_unavailable()
    }
}

macro_rules! vault_api_methods {
    ($($method_const:path => $service_fn:ident($params:ty) -> $response:ty =>
        [$summary:expr, $description:expr], access: $access:expr,
        http: ($verb:ident, $path:literal, [$(($parameter:literal, $field:literal)),*], [$($query:literal),*], $transfer:ident, $success:ident)),+ $(,)?) => {
        pub(crate) fn vault_method_access(method: &str) -> Option<MethodAccess> {
            match method {
                $($method_const => Some($access),)+
                _ => None,
            }
        }

        /// One entry per vault operation in declaration order. Generated by
        /// the same macro invocation as the dispatcher, so the manifest
        /// cannot drift from it.
        pub fn vault_method_manifest() -> Vec<MethodSpec> {
            vec![
                $(
                    MethodSpec {
                        method: $method_const,
                        notifications: &[],
                        scope: ($access).scope(),
                        access: $access,
                        summary: $summary,
                        description: $description,
                        params_type: crate::http_contract::canonical_type_name::<$params>(),
                        result_type: crate::http_contract::canonical_type_name::<$response>().into(),
                        http: HttpBinding { verb: HttpVerb::$verb, path: $path, path_fields: &[$(HttpPathField { parameter: $parameter, field: $field }),*], query_fields: &[$($query),*], transfer: HttpTransfer::$transfer, success: HttpSuccess::$success },
                        register_schemas: |generator| MethodSchemas {
                            params: generator.subschema_for::<$params>(),
                            result: generator.subschema_for::<$response>(),
                        },
                    },
                )+
            ]
        }
    };
}

/// Whether a method manages a vault's contents.
pub fn is_vault_method(method: &str) -> bool {
    vault_method_access(method).is_some()
}

/// Invoke a consumer with the canonical typed vault operations and their
/// HTTP bindings.
#[macro_export]
macro_rules! for_each_vault_operation {
    ($consumer:ident) => {
        $consumer! {
    $crate::METHOD_CREDENTIALS_CREATE => create_credential($crate::CredentialCreateParams) -> $crate::CredentialCreateResponse =>
        ["Create a credential", "Encrypts the secret on receipt and returns only metadata; an id in use is a conflict. With oauth, the secret is an access token the runtime refreshes through the given token endpoint. Brokered is the default and exposure is immutable; only a retrievable credential can be leased or bound. In a shared vault a brokered credential needs an audience."], access: $crate::MethodAccess::Vault($crate::VaultAction::Configure),
        http: (POST, "/api/v1/vaults/{vault}/credentials", [("vault", "vault")], [], Json, Ok),
    $crate::METHOD_CREDENTIALS_LIST => list_credentials($crate::CredentialListParams) -> $crate::CredentialListResponse =>
        ["List credentials", "Lists non-secret metadata of the vault's credentials, optionally filtered by status."], access: $crate::MethodAccess::Vault($crate::VaultAction::Read),
        http: (GET, "/api/v1/vaults/{vault}/credentials", [("vault", "vault")], ["status"], Json, Ok),
    $crate::METHOD_CREDENTIALS_READ => read_credential($crate::CredentialReadParams) -> $crate::CredentialReadResponse =>
        ["Read credential metadata", "Returns creator attribution, provider binding, scopes, audience, expiry, status, and secret-presence flags; the secret and any refresh token are never returned."], access: $crate::MethodAccess::Vault($crate::VaultAction::Read),
        http: (GET, "/api/v1/vaults/{vault}/credentials/{credentialId}", [("vault", "vault"), ("credentialId", "credentialId")], [], Json, Ok),
    $crate::METHOD_CREDENTIALS_PUT => put_credential($crate::CredentialPutParams) -> $crate::CredentialPutResponse =>
        ["Declare a token credential", "Makes the token credential of this id exist with these settings. A supplied secret replaces a different stored one; without one the stored secret is kept, or a new credential has none and fails every use until set. In a shared vault a brokered credential needs an audience. Conflict: another kind of credential, a revoked one, or changed exposure."], access: $crate::MethodAccess::Vault($crate::VaultAction::Configure),
        http: (PUT, "/api/v1/vaults/{vault}/credentials/{credentialId}", [("vault", "vault"), ("credentialId", "credentialId")], [], Json, Ok),
    $crate::METHOD_CREDENTIALS_REVOKE => revoke_credential($crate::CredentialRevokeParams) -> $crate::CredentialRevokeResponse =>
        ["Revoke a credential", "Marks the credential unusable by token consumers while retaining non-secret audit metadata. In a shared vault this applies to every universe that has the vault, from its next request."], access: $crate::MethodAccess::Vault($crate::VaultAction::Configure),
        http: (POST, "/api/v1/vaults/{vault}/credentials/{credentialId}/revoke", [("vault", "vault"), ("credentialId", "credentialId")], [], Json, Ok),
    $crate::METHOD_PROVIDERS_CREATE => create_credential_provider($crate::CredentialProviderCreateParams) -> $crate::CredentialProviderCreateResponse =>
        ["Register a credential provider", "Creates a model provider or GitHub App under the given id or an allocated one; an id in use is a conflict. API keys and private keys are encrypted on receipt and later shown only as hasSecret. A shared vault refuses a model provider that authenticates with a sign-in credential, and a new provider there is not bindable unless set."], access: $crate::MethodAccess::Vault($crate::VaultAction::Configure),
        http: (POST, "/api/v1/vaults/{vault}/providers", [("vault", "vault")], [], Json, Ok),
    $crate::METHOD_PROVIDERS_LIST => list_credential_providers($crate::CredentialProviderListParams) -> $crate::CredentialProviderListResponse =>
        ["List credential providers", "Lists non-secret model provider and GitHub App records of the vault."], access: $crate::MethodAccess::Vault($crate::VaultAction::Read),
        http: (GET, "/api/v1/vaults/{vault}/providers", [("vault", "vault")], [], Json, Ok),
    $crate::METHOD_PROVIDERS_READ => read_credential_provider($crate::CredentialProviderReadParams) -> $crate::CredentialProviderReadResponse =>
        ["Read credential provider metadata", "Returns provider kind, non-secret configuration, secret-presence state, bindable setting and status; stored secrets are never returned."], access: $crate::MethodAccess::Vault($crate::VaultAction::Read),
        http: (GET, "/api/v1/vaults/{vault}/providers/{providerId}", [("vault", "vault"), ("providerId", "providerId")], [], Json, Ok),
    $crate::METHOD_PROVIDERS_PUT => put_credential_provider($crate::CredentialProviderPutParams) -> $crate::CredentialProviderPutResponse =>
        ["Declare a credential provider", "Makes the provider of this id exist with this configuration and, if given, this secret; one left out is kept, removed only by clearSecret. One that differs is rewritten in place after validation. Endpoint header credentials come from the same vault. A shared vault refuses a model provider that signs in, and a new provider there is not bindable unless set."], access: $crate::MethodAccess::Vault($crate::VaultAction::Configure),
        http: (PUT, "/api/v1/vaults/{vault}/providers/{providerId}", [("vault", "vault"), ("providerId", "providerId")], [], Json, Ok),
    $crate::METHOD_PROVIDERS_DELETE => delete_credential_provider($crate::CredentialProviderDeleteParams) -> $crate::CredentialProviderDeleteResponse =>
        ["Delete a credential provider", "Deletes the provider record and its directly stored secret; separately stored credentials remain independent records. Universes that use the provider stop finding it from their next request."], access: $crate::MethodAccess::Vault($crate::VaultAction::Configure),
        http: (DELETE, "/api/v1/vaults/{vault}/providers/{providerId}", [("vault", "vault"), ("providerId", "providerId")], [], Json, Ok),
    $crate::METHOD_PROVIDERS_INSTALLATIONS_LIST => list_provider_installations($crate::ProviderInstallationListParams) -> $crate::ProviderInstallationListResponse =>
        ["List GitHub App installations", "Uses the private key of a GitHub App registered in the vault to query the installations it can reach and returns their account and permission metadata without tokens."], access: $crate::MethodAccess::Vault($crate::VaultAction::Configure),
        http: (GET, "/api/v1/vaults/{vault}/providers/{providerId}/installations", [("vault", "vault"), ("providerId", "providerId")], [], Json, Ok),
    $crate::METHOD_PROVIDERS_INSTALLATIONS_CONNECT => connect_provider_installation($crate::ProviderInstallationConnectParams) -> $crate::ProviderInstallationConnectResponse =>
        ["Connect a GitHub App installation", "Creates or refreshes a vault credential for one installation of a GitHub App in the vault: the one named by id or account, else its only one. No token is returned; the broker mints short-lived ones on use. Only a retrievable credential can be bound or leased. In a shared vault every universe that has the vault gets tokens with the installation's full reach."], access: $crate::MethodAccess::Vault($crate::VaultAction::Configure),
        http: (POST, "/api/v1/vaults/{vault}/providers/{providerId}/installations/connect", [("vault", "vault"), ("providerId", "providerId")], [], Json, Ok),
        }
    };
}

for_each_vault_operation!(vault_api_methods);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn vault_methods_name_the_vault_in_their_input() {
        let params: CredentialPutParams = serde_json::from_value(json!({
            "vault": "research-shared",
            "credentialId": "tracker-token",
            "exposure": "brokered",
            "secret": "secret-token",
            "audience": "https://tracker.example.com",
        }))
        .expect("decode");
        assert_eq!(params.vault, "research-shared");
        assert_eq!(params.credential_id, "tracker-token");
        assert!(!format!("{params:?}").contains("secret-token"));

        let params: CredentialProviderPutParams = serde_json::from_value(json!({
            "vault": "research-shared",
            "providerId": "openai",
            "config": { "type": "modelApiKey" },
            "secret": "sk-secret-key",
        }))
        .expect("decode");
        assert_eq!(params.vault, "research-shared");
        assert!(!format!("{params:?}").contains("sk-secret-key"));

        for schema in [
            schemars::schema_for!(CredentialListParams).to_value(),
            schemars::schema_for!(CredentialProviderListParams).to_value(),
        ] {
            assert!(schema["properties"].get("includeAttached").is_none());
            let required: Vec<&str> = schema["required"]
                .as_array()
                .expect("required")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(required, ["vault"]);
        }
    }

    #[test]
    fn vault_methods_carry_the_vault_scope_and_address_a_vault() {
        let manifest = vault_method_manifest();
        for spec in &manifest {
            assert!(is_vault_method(spec.method), "{}", spec.method);
            assert_eq!(spec.scope, MethodScope::Vault, "{}", spec.method);
            assert!(
                matches!(spec.access, MethodAccess::Vault(_)),
                "{}",
                spec.method
            );
            assert_eq!(spec.access.recommended_role(), None, "{}", spec.method);
            assert!(
                spec.http.path.starts_with("/api/v1/vaults/{vault}/"),
                "{}",
                spec.method
            );
            assert_eq!(
                spec.http
                    .path_fields
                    .first()
                    .map(|p| (p.parameter, p.field)),
                Some(("vault", "vault")),
                "{}",
                spec.method
            );
            assert_eq!(method_access(spec.method), Some(spec.access));
        }
    }

    /// The whole surface that manages a vault's contents.
    const VAULT_METHODS: [(&str, &str, &str); 12] = [
        (
            METHOD_CREDENTIALS_CREATE,
            "POST",
            "/api/v1/vaults/{vault}/credentials",
        ),
        (
            METHOD_CREDENTIALS_LIST,
            "GET",
            "/api/v1/vaults/{vault}/credentials",
        ),
        (
            METHOD_CREDENTIALS_READ,
            "GET",
            "/api/v1/vaults/{vault}/credentials/{credentialId}",
        ),
        (
            METHOD_CREDENTIALS_PUT,
            "PUT",
            "/api/v1/vaults/{vault}/credentials/{credentialId}",
        ),
        (
            METHOD_CREDENTIALS_REVOKE,
            "POST",
            "/api/v1/vaults/{vault}/credentials/{credentialId}/revoke",
        ),
        (
            METHOD_PROVIDERS_CREATE,
            "POST",
            "/api/v1/vaults/{vault}/providers",
        ),
        (
            METHOD_PROVIDERS_LIST,
            "GET",
            "/api/v1/vaults/{vault}/providers",
        ),
        (
            METHOD_PROVIDERS_READ,
            "GET",
            "/api/v1/vaults/{vault}/providers/{providerId}",
        ),
        (
            METHOD_PROVIDERS_PUT,
            "PUT",
            "/api/v1/vaults/{vault}/providers/{providerId}",
        ),
        (
            METHOD_PROVIDERS_DELETE,
            "DELETE",
            "/api/v1/vaults/{vault}/providers/{providerId}",
        ),
        (
            METHOD_PROVIDERS_INSTALLATIONS_LIST,
            "GET",
            "/api/v1/vaults/{vault}/providers/{providerId}/installations",
        ),
        (
            METHOD_PROVIDERS_INSTALLATIONS_CONNECT,
            "POST",
            "/api/v1/vaults/{vault}/providers/{providerId}/installations/connect",
        ),
    ];

    #[test]
    fn the_vault_surface_is_exactly_these_methods_and_routes() {
        let manifest = vault_method_manifest();
        let published: Vec<(&str, &str, &str)> = manifest
            .iter()
            .map(|spec| (spec.method, spec.http.verb.as_str(), spec.http.path))
            .collect();
        assert_eq!(published, VAULT_METHODS);
    }

    /// No universe method manages credentials or providers any more: the
    /// universe keeps only its vault list and leasing.
    #[test]
    fn the_universe_keeps_only_its_vault_list_and_leases() {
        let universe: Vec<&str> = method_manifest()
            .iter()
            .filter(|spec| {
                matches!(
                    MethodGroup::of(spec.method),
                    Some(
                        MethodGroup::Credentials
                            | MethodGroup::CredentialsLease
                            | MethodGroup::Providers
                            | MethodGroup::Vaults
                    )
                )
            })
            .map(|spec| spec.method)
            .collect();
        assert_eq!(universe, [METHOD_VAULTS_LIST, METHOD_CREDENTIALS_LEASE]);
    }

    #[test]
    fn an_own_vault_is_gated_by_the_universe_action() {
        assert_eq!(VaultAction::Read.on_own_vault(), UniverseAction::Read);
        assert_eq!(
            VaultAction::Configure.on_own_vault(),
            UniverseAction::ConfigureResource
        );
    }

    #[test]
    fn vault_access_is_a_kind_and_an_action_on_the_wire() {
        assert_eq!(
            serde_json::to_value(MethodAccess::Vault(VaultAction::Read)).unwrap(),
            json!({"kind": "vault", "action": "read"})
        );
        assert_eq!(
            serde_json::to_value(MethodAccess::Vault(VaultAction::Configure)).unwrap(),
            json!({"kind": "vault", "action": "configure"})
        );
        assert_eq!(
            serde_json::from_value::<MethodAccess>(json!({"kind": "vault", "action": "configure"}))
                .unwrap(),
            MethodAccess::Vault(VaultAction::Configure)
        );
    }

    struct NoVaults;

    impl VaultApiService for NoVaults {}

    #[tokio::test(flavor = "current_thread")]
    async fn a_host_without_vaults_refuses_every_vault_method() {
        let error = NoVaults
            .list_credential_providers(CredentialProviderListParams {
                vault: "shared".to_owned(),
            })
            .await
            .expect_err("unavailable");
        assert_eq!(error.kind, AgentApiErrorKind::Internal);
    }
}
