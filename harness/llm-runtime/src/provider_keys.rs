//! Universe model-provider resolution.
//!
//! Mirrors the [`crate::secrets`] boundary: `llm-runtime` owns this narrow
//! trait and stays free of auth and store dependencies; hosting runtimes adapt
//! their provider/secret stores to it. Resolution happens immediately before a
//! provider request is sent, and the credential travels as a transport header
//! — it never enters materialized or persisted request blobs.
//!
//! A resolver answers `Ok(None)` when the universe declares no record for a
//! provider; [`resolve_provider_route`] turns that into
//! [`ProviderKeyError::NotConfigured`] for every provider id, before any
//! network I/O. Built-in providers differ only in that a record without an
//! endpoint uses the client's default transport; a custom provider record
//! must name its endpoint.

use std::collections::BTreeMap;

use async_trait::async_trait;
use harness::{ModelSelection, ProviderApiKind};
use llm_clients::EndpointOverride;
use thiserror::Error;

use crate::{error::LlmAdapterError, secrets::ResolvedSecretValue};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProviderKeyError {
    /// A stored credential record exists for the provider but must not be
    /// used (disabled, missing credential, unusable grant, missing or
    /// mismatched endpoint). Adapters fail the request before any I/O.
    #[error("stored credential for model provider {provider_id} is not usable: {message}")]
    NotUsable {
        provider_id: String,
        message: String,
    },

    /// The provider is declared to take an API key and none is set yet.
    /// `message` names the provider and where to set its key, and is what the
    /// user sees, word for word.
    #[error("{message}")]
    KeyNotSet {
        provider_id: String,
        message: String,
    },

    /// The universe declares no record for the provider. `message` names the
    /// provider and where to add it, and is what the user sees, word for word.
    #[error("{message}")]
    NotConfigured {
        provider_id: String,
        message: String,
    },

    #[error("stored credential lookup failed for model provider {provider_id}: {message}")]
    Backend {
        provider_id: String,
        message: String,
    },
}

impl ProviderKeyError {
    /// The provider has no record the universe can use.
    pub fn not_configured(provider_id: impl Into<String>) -> Self {
        let provider_id = provider_id.into();
        Self::NotConfigured {
            message: format!(
                "model provider {provider_id} is not configured for this universe; add it under Models"
            ),
            provider_id,
        }
    }
}

/// How a resolved provider credential is sent on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderAuthScheme {
    /// Provider API key in the provider's native key header.
    ApiKey,
    /// OAuth access token as `Authorization: Bearer` (plus provider OAuth
    /// beta headers where required).
    Bearer,
}

/// A resolved provider credential plus the scheme it must be sent with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedProviderAuth {
    pub value: ResolvedSecretValue,
    pub scheme: ProviderAuthScheme,
    audience: Option<String>,
}

/// Validated per-provider endpoint plus its admitted API kinds. Built with the
/// endpoint's plain headers; headers that carry a credential are added to
/// `transport` one by one once their tokens are resolved.
#[derive(Clone, Debug)]
pub struct ResolvedEndpoint {
    pub transport: EndpointOverride,
    pub api_kinds: BTreeMap<String, ()>,
}

impl ResolvedEndpoint {
    pub fn new(
        base_url: &str,
        headers: &BTreeMap<String, String>,
        api_kinds: impl IntoIterator<Item = String>,
    ) -> Result<Self, llm_clients::LlmApiError> {
        Ok(Self {
            transport: EndpointOverride::from_parts(base_url, headers)?,
            api_kinds: api_kinds.into_iter().map(|kind| (kind, ())).collect(),
        })
    }

    pub fn supports(&self, api_kind: &str) -> bool {
        self.api_kinds.contains_key(api_kind)
    }
}

/// Authentication and transport selected for one model provider.
#[derive(Clone, Debug)]
pub struct ResolvedModelProvider {
    pub auth: Option<ResolvedProviderAuth>,
    pub endpoint: Option<ResolvedEndpoint>,
}

impl ResolvedModelProvider {
    pub fn as_request_auth(&self) -> llm_clients::RequestAuth<'_> {
        self.auth
            .as_ref()
            .map(ResolvedProviderAuth::as_request_auth)
            .unwrap_or(llm_clients::RequestAuth::None)
    }
}

impl ResolvedProviderAuth {
    pub fn api_key(value: impl Into<String>) -> Self {
        Self {
            value: ResolvedSecretValue::new(value),
            scheme: ProviderAuthScheme::ApiKey,
            audience: None,
        }
    }

    pub fn bearer(value: impl Into<String>) -> Self {
        Self::bearer_for_audience(value, None)
    }

    pub fn bearer_for_audience(value: impl Into<String>, audience: Option<String>) -> Self {
        Self {
            value: ResolvedSecretValue::new(value),
            scheme: ProviderAuthScheme::Bearer,
            audience,
        }
    }

    pub fn as_request_auth(&self) -> llm_clients::RequestAuth<'_> {
        match self.scheme {
            ProviderAuthScheme::ApiKey => llm_clients::RequestAuth::ApiKey(self.value.expose()),
            ProviderAuthScheme::Bearer if let Some(audience) = &self.audience => {
                llm_clients::RequestAuth::ScopedBearer(llm_clients::ScopedBearer::new(
                    self.value.expose(),
                    audience,
                ))
            }
            ProviderAuthScheme::Bearer => llm_clients::RequestAuth::Bearer(self.value.expose()),
        }
    }
}

/// Resolves the stored credential for a model provider id
/// (`ModelSelection.provider_id`) at provider-send time.
#[async_trait]
pub trait ModelProviderResolver: Send + Sync {
    /// `Ok(None)` when the universe declares no record for the provider.
    async fn resolve_model_provider(
        &self,
        provider_id: &str,
    ) -> Result<Option<ResolvedModelProvider>, ProviderKeyError>;
}

/// Resolve the request's provider through the adapter's resolver, mapping
/// failures into the adapter error space. An adapter without a resolver gets
/// `None` and sends the key its client was configured with; this is for
/// direct users such as tests and the evaluator. With a resolver, resolution
/// is strict and the provider's auth always comes from it.
pub(crate) async fn resolve_model_provider(
    resolver: Option<&dyn ModelProviderResolver>,
    model: &ModelSelection,
) -> Result<Option<ResolvedModelProvider>, LlmAdapterError> {
    let Some(resolver) = resolver else {
        return Ok(None);
    };
    resolve_provider_route(
        resolver,
        &model.provider_id,
        provider_api_kind_name(&model.api_kind),
    )
    .await
    .map(Some)
    .map_err(|error| match error {
        ProviderKeyError::KeyNotSet { message, .. }
        | ProviderKeyError::NotConfigured { message, .. } => {
            LlmAdapterError::ProviderNotConfigured { message }
        }
        error => LlmAdapterError::ProviderKeyResolution {
            transient: matches!(error, ProviderKeyError::Backend { .. }),
            message: error.to_string(),
        },
    })
}

/// Resolve a protocol route without extending the harness's generation model
/// enum. A provider the universe does not declare is
/// [`ProviderKeyError::NotConfigured`], whatever its id. Only built-in
/// providers may leave the endpoint to the client's default transport, and
/// then only for their own API family: that transport sends the key to the
/// provider's own service.
pub async fn resolve_provider_route(
    resolver: &dyn ModelProviderResolver,
    provider_id: &str,
    api_kind: &str,
) -> Result<ResolvedModelProvider, ProviderKeyError> {
    let resolved = resolver
        .resolve_model_provider(provider_id)
        .await?
        .ok_or_else(|| ProviderKeyError::not_configured(provider_id))?;
    if resolved.endpoint.is_none() {
        match builtin_admits(provider_id, api_kind) {
            Some(true) => {}
            Some(false) => {
                return Err(ProviderKeyError::NotUsable {
                    provider_id: provider_id.into(),
                    message: format!(
                        "built-in model provider {provider_id} without an endpoint does not admit API kind {api_kind}"
                    ),
                });
            }
            None => {
                return Err(ProviderKeyError::NotUsable {
                    provider_id: provider_id.into(),
                    message: format!(
                        "custom model provider {provider_id} has no endpoint configuration"
                    ),
                });
            }
        }
    }
    if let Some(endpoint) = &resolved.endpoint
        && !endpoint.supports(api_kind)
    {
        return Err(ProviderKeyError::NotUsable {
            provider_id: provider_id.into(),
            message: format!(
                "model provider {} endpoint does not admit API kind {}",
                provider_id, api_kind
            ),
        });
    }
    Ok(resolved)
}

/// Whether a built-in provider's default transport serves `api_kind`, or
/// `None` for a provider that is not built in. The default transport goes to
/// the provider's own service, which speaks only its own API family.
fn builtin_admits(provider_id: &str, api_kind: &str) -> Option<bool> {
    match provider_id {
        "openai" => Some(api_kind.starts_with("openai:")),
        "anthropic" => Some(api_kind == "anthropic:messages"),
        _ => None,
    }
}

fn provider_api_kind_name(api_kind: &ProviderApiKind) -> &'static str {
    match api_kind {
        ProviderApiKind::OpenAiResponses => "openai:responses",
        ProviderApiKind::OpenAiCompletions => "openai:completions",
        ProviderApiKind::AnthropicMessages => "anthropic:messages",
    }
}

/// Fixed-map resolver for tests.
#[derive(Clone, Debug, Default)]
pub struct StaticModelProviders {
    providers: BTreeMap<String, ResolvedModelProvider>,
}

impl StaticModelProviders {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_key(mut self, provider_id: impl Into<String>, key: impl Into<String>) -> Self {
        self.providers.insert(
            provider_id.into(),
            ResolvedModelProvider {
                auth: Some(ResolvedProviderAuth::api_key(key)),
                endpoint: None,
            },
        );
        self
    }

    pub fn with_bearer(mut self, provider_id: impl Into<String>, token: impl Into<String>) -> Self {
        self.providers.insert(
            provider_id.into(),
            ResolvedModelProvider {
                auth: Some(ResolvedProviderAuth::bearer(token)),
                endpoint: None,
            },
        );
        self
    }

    pub fn with_provider(
        mut self,
        provider_id: impl Into<String>,
        provider: ResolvedModelProvider,
    ) -> Self {
        self.providers.insert(provider_id.into(), provider);
        self
    }
}

#[async_trait]
impl ModelProviderResolver for StaticModelProviders {
    async fn resolve_model_provider(
        &self,
        provider_id: &str,
    ) -> Result<Option<ResolvedModelProvider>, ProviderKeyError> {
        Ok(self.providers.get(provider_id).cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(api_kind: ProviderApiKind, provider_id: &str) -> ModelSelection {
        ModelSelection {
            api_kind,
            provider_id: provider_id.to_owned(),
            model: "model".to_owned(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn static_resolver_resolves_known_providers() {
        let resolver = StaticModelProviders::new()
            .with_key("openai", "key-123")
            .with_bearer("anthropic", "token-456");

        let auth = resolver
            .resolve_model_provider("openai")
            .await
            .expect("resolve")
            .expect("auth present");
        let auth = auth.auth.expect("auth");
        assert_eq!(auth.value.expose(), "key-123");
        assert_eq!(auth.scheme, ProviderAuthScheme::ApiKey);

        let auth = resolver
            .resolve_model_provider("anthropic")
            .await
            .expect("resolve")
            .expect("auth present");
        let auth = auth.auth.expect("auth");
        assert_eq!(auth.value.expose(), "token-456");
        assert_eq!(auth.scheme, ProviderAuthScheme::Bearer);

        let missing = resolver
            .resolve_model_provider("missing")
            .await
            .expect("resolve");
        assert!(missing.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn without_a_resolver_the_client_key_is_used() {
        let resolved =
            resolve_model_provider(None, &selection(ProviderApiKind::OpenAiResponses, "openai"))
                .await
                .expect("no resolution to fail");
        assert!(resolved.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_undeclared_provider_is_not_configured_whatever_its_id() {
        let resolver = StaticModelProviders::new();
        for (api_kind, provider_id) in [
            (ProviderApiKind::OpenAiResponses, "openai"),
            (ProviderApiKind::OpenAiCompletions, "openai"),
            (ProviderApiKind::AnthropicMessages, "anthropic"),
            (ProviderApiKind::OpenAiCompletions, "openrouter"),
        ] {
            let error = resolve_model_provider(Some(&resolver), &selection(api_kind, provider_id))
                .await
                .expect_err("no record to use");
            assert!(
                matches!(error, LlmAdapterError::ProviderNotConfigured { .. }),
                "{provider_id}: {error:?}"
            );
            assert_eq!(
                error.to_string(),
                format!(
                    "model provider {provider_id} is not configured for this universe; add it under Models"
                )
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn custom_provider_needs_an_endpoint_that_admits_the_selected_api_kind() {
        let key_only = StaticModelProviders::new().with_key("openrouter", "key");
        let missing_endpoint = resolve_model_provider(
            Some(&key_only),
            &selection(ProviderApiKind::OpenAiCompletions, "openrouter"),
        )
        .await;
        assert!(matches!(
            missing_endpoint,
            Err(LlmAdapterError::ProviderKeyResolution {
                transient: false,
                ..
            })
        ));

        let endpoint = ResolvedEndpoint::new(
            "http://127.0.0.1:8080/v1",
            &BTreeMap::new(),
            ["openai:completions".to_owned()],
        )
        .expect("endpoint");
        let resolver = StaticModelProviders::new().with_provider(
            "openrouter",
            ResolvedModelProvider {
                auth: None,
                endpoint: Some(endpoint),
            },
        );
        let accepted = resolve_model_provider(
            Some(&resolver),
            &selection(ProviderApiKind::OpenAiCompletions, "openrouter"),
        )
        .await
        .expect("accepted")
        .expect("provider");
        assert!(matches!(
            accepted.as_request_auth(),
            llm_clients::RequestAuth::None
        ));

        let rejected = resolve_model_provider(
            Some(&resolver),
            &selection(ProviderApiKind::OpenAiResponses, "openrouter"),
        )
        .await;
        assert!(matches!(
            rejected,
            Err(LlmAdapterError::ProviderKeyResolution {
                transient: false,
                ..
            })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_builtin_provider_record_may_leave_the_endpoint_to_the_client() {
        let resolver = StaticModelProviders::new().with_key("openai", "stored-key");
        let resolved = resolve_model_provider(
            Some(&resolver),
            &selection(ProviderApiKind::OpenAiResponses, "openai"),
        )
        .await
        .expect("accepted")
        .expect("provider");
        assert!(resolved.endpoint.is_none());
        assert!(matches!(
            resolved.as_request_auth(),
            llm_clients::RequestAuth::ApiKey("stored-key")
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_builtin_provider_without_an_endpoint_admits_only_its_own_api_family() {
        let resolver = StaticModelProviders::new()
            .with_key("openai", "openai-key")
            .with_key("anthropic", "anthropic-key");
        for (provider_id, api_kind) in [
            ("openai", "openai:responses"),
            ("openai", "openai:completions"),
            ("openai", "openai:audio-transcriptions"),
            ("openai", "openai:decisions"),
            ("openai", "openai:images"),
            ("anthropic", "anthropic:messages"),
        ] {
            resolve_provider_route(&resolver, provider_id, api_kind)
                .await
                .unwrap_or_else(|error| panic!("{provider_id} {api_kind}: {error}"));
        }
        // The default transport would send one provider's key to the other's
        // service.
        for (provider_id, api_kind) in [
            ("anthropic", "openai:audio-transcriptions"),
            ("anthropic", "openai:responses"),
            ("anthropic", "openai:completions"),
            ("openai", "anthropic:messages"),
            ("openai", "openrouter:decisions"),
            ("openai", "openrouter:images"),
        ] {
            let error = resolve_provider_route(&resolver, provider_id, api_kind)
                .await
                .expect_err("another family needs an endpoint");
            assert!(
                matches!(&error, ProviderKeyError::NotUsable { provider_id: id, .. } if id == provider_id),
                "{provider_id} {api_kind}: {error:?}"
            );
        }
        let error = resolve_model_provider(
            Some(&resolver),
            &selection(ProviderApiKind::OpenAiResponses, "anthropic"),
        )
        .await
        .expect_err("no key is sent");
        assert!(matches!(
            error,
            LlmAdapterError::ProviderKeyResolution {
                transient: false,
                ..
            }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_provider_without_its_key_fails_with_the_resolvers_words() {
        struct KeyNotSet;
        #[async_trait]
        impl ModelProviderResolver for KeyNotSet {
            async fn resolve_model_provider(
                &self,
                provider_id: &str,
            ) -> Result<Option<ResolvedModelProvider>, ProviderKeyError> {
                Err(ProviderKeyError::KeyNotSet {
                    provider_id: provider_id.to_owned(),
                    message: format!("model provider {provider_id} has no API key yet"),
                })
            }
        }
        let error = resolve_model_provider(
            Some(&KeyNotSet),
            &selection(ProviderApiKind::OpenAiResponses, "openai"),
        )
        .await
        .expect_err("no key to send");
        assert!(matches!(
            error,
            LlmAdapterError::ProviderNotConfigured { .. }
        ));
        assert_eq!(
            error.to_string(),
            "model provider openai has no API key yet"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn backend_failures_stay_transient() {
        struct Outage;
        #[async_trait]
        impl ModelProviderResolver for Outage {
            async fn resolve_model_provider(
                &self,
                provider_id: &str,
            ) -> Result<Option<ResolvedModelProvider>, ProviderKeyError> {
                Err(ProviderKeyError::Backend {
                    provider_id: provider_id.to_owned(),
                    message: "connection reset".to_owned(),
                })
            }
        }
        let error = resolve_model_provider(
            Some(&Outage),
            &selection(ProviderApiKind::AnthropicMessages, "anthropic"),
        )
        .await
        .expect_err("lookup failed");
        assert!(matches!(
            error,
            LlmAdapterError::ProviderKeyResolution {
                transient: true,
                ..
            }
        ));
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;
    #[tokio::test(flavor = "current_thread")]
    async fn transcription_routes_require_matching_explicit_custom_endpoints() {
        let undeclared = StaticModelProviders::new();
        for provider_id in ["openai", "custom"] {
            let error =
                resolve_provider_route(&undeclared, provider_id, "openai:audio-transcriptions")
                    .await
                    .expect_err("no record to use");
            assert_eq!(error, ProviderKeyError::not_configured(provider_id));
        }
        let builtin = StaticModelProviders::new().with_key("openai", "stored-key");
        let resolved = resolve_provider_route(&builtin, "openai", "openai:audio-transcriptions")
            .await
            .unwrap();
        assert!(resolved.endpoint.is_none());
        assert!(resolved.auth.is_some());

        let route = ResolvedModelProvider {
            auth: None,
            endpoint: Some(
                ResolvedEndpoint::new(
                    "http://localhost:9999/v1",
                    &BTreeMap::new(),
                    ["openai:audio-transcriptions".into()],
                )
                .unwrap(),
            ),
        };
        let resolver = StaticModelProviders::new().with_provider("custom", route);
        let resolved = resolve_provider_route(&resolver, "custom", "openai:audio-transcriptions")
            .await
            .unwrap();
        assert!(resolved.auth.is_none());
        assert!(matches!(
            resolve_provider_route(&resolver, "custom", "openai:responses").await,
            Err(ProviderKeyError::NotUsable { .. })
        ));
    }
}
