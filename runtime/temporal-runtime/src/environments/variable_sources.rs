//! Whether a secret can supply a variable right now, judged from its record
//! alone. Lists show it to people, and commands that start without the
//! variable name it to the agent, so both say the same.

use ::credentials::{
    CredentialProviderKind, CredentialProviderRecord, CredentialProviderStatus, CredentialRecord,
    CredentialStatus,
};
use ::environments::{require_bindable_credential, require_bindable_provider};

/// Why commands do not get the value of this credential, or `None` if its
/// record speaks for it. A token that is renewed when it is used can still
/// fail to be renewed.
pub(crate) fn credential_problem(credential: &CredentialRecord, now_ms: i64) -> Option<String> {
    let id = &credential.credential_id;
    match credential.status {
        CredentialStatus::Active => {}
        CredentialStatus::Revoked => return Some(format!("credential {id} was revoked")),
        CredentialStatus::NeedsReauth => {
            return Some(format!("credential {id} needs someone to sign in again"));
        }
        CredentialStatus::Failed => {
            return Some(format!("credential {id} failed and has to be set up again"));
        }
    }
    if let Err(refusal) = require_bindable_credential(id, credential.exposure) {
        return Some(refusal.to_string());
    }
    // Only a stored token can lack its value or be past its time; every other
    // kind is minted or renewed on use.
    if credential.provider_kind == CredentialProviderKind::StaticToken {
        if credential.access_token_secret.is_none() {
            return Some(format!("credential {id} has no value yet"));
        }
        if credential.refresh_token_secret.is_none()
            && credential
                .expires_at_ms
                .is_some_and(|expires_at_ms| expires_at_ms <= now_ms)
        {
            return Some(format!("credential {id} has expired"));
        }
    }
    None
}

/// Why commands do not get the API key of this provider, or `None`.
pub(crate) fn provider_problem(provider: &CredentialProviderRecord) -> Option<String> {
    let id = &provider.provider_id;
    if provider.status != CredentialProviderStatus::Active {
        return Some(format!("model provider {id} is switched off"));
    }
    if let Err(refusal) = require_bindable_provider(id, provider.provider_kind, provider.bindable) {
        return Some(refusal.to_string());
    }
    if provider.credential_secret.is_none() {
        return Some(::credentials::model_api_key_not_set_message(id.as_str()));
    }
    None
}
