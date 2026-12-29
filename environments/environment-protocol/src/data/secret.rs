//! Secrets handed to a command or a configured server.

use std::borrow::Cow;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::bytes::SecretString;

/// One entry of `secretEnv`. Secrets are masked in the program's output.
/// A plain setting can use the same file delivery without masking.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretVariable {
    pub value: SecretString,
    /// What the variable holds; the secret itself when absent. Any other
    /// delivery needs its capability under `capabilities.secrets`.
    #[serde(
        rename = "as",
        default,
        skip_serializing_if = "SecretDelivery::is_default"
    )]
    pub delivery: SecretDelivery,
    /// How `value` encodes the secret; plain text when absent. An encoded
    /// secret can only be delivered as a file, which holds the decoded
    /// bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<SecretEncoding>,
    /// The addresses the secret is meant to be sent to, each covering
    /// everything below it; empty when its owner named none. A statement
    /// about the secret, not an instruction: a daemon that keeps the secret
    /// away from programs must hold to it, and any other daemon may ignore
    /// it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audience: Vec<String>,
}

impl SecretVariable {
    /// A text secret that the variable holds itself.
    pub fn value(value: impl Into<SecretString>) -> Self {
        Self {
            value: value.into(),
            delivery: SecretDelivery::Value,
            encoding: None,
            audience: Vec::new(),
        }
    }

    /// The secret itself: the text, or the bytes it encodes.
    pub fn bytes(&self) -> Result<Cow<'_, [u8]>, SecretEncodingError> {
        let text = self.value.expose();
        match self.encoding {
            None => Ok(Cow::Borrowed(text.as_bytes())),
            Some(SecretEncoding::Base64) => BASE64_STANDARD
                .decode(text)
                .map(Cow::Owned)
                .map_err(|_| SecretEncodingError),
        }
    }
}

/// A `value` that its `encoding` cannot decode. Says nothing about the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("the secret is not padded standard base64")]
pub struct SecretEncodingError;

/// Whether Windows takes `name` for a device in every directory, so that a
/// file delivered under it could never be written there.
pub fn is_windows_device(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ["CON", "PRN", "AUX", "NUL"].contains(&name.as_str())
        || ["COM", "LPT"].iter().any(|port| {
            name.strip_prefix(port)
                .is_some_and(|number| number.len() == 1 && number.as_bytes()[0].is_ascii_digit())
        })
}

/// How a program gets a secret or a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum SecretDelivery {
    /// The variable holds the secret.
    #[default]
    Value,
    /// The variable holds the absolute path of a private file with the
    /// secret. The path of a name never changes; the file is replaced as a
    /// whole when the secret changes, and removed when a later start's
    /// `secretFiles` no longer names it. A text secret always ends with a
    /// line break in the file. Needs `capabilities.secrets.file`.
    File,
    /// A plain setting written to a file just like `file`. Its content
    /// stays visible in output. Needs `capabilities.secrets.file`.
    PlainFile,
    /// The variable holds a placeholder. Whatever carries the program's
    /// requests puts the secret in its place, outside the program's reach
    /// and only toward `audience`. Needs `capabilities.secrets.hidden`.
    Hidden,
}

impl SecretDelivery {
    pub fn is_default(&self) -> bool {
        *self == Self::Value
    }
}

/// The encoding of a secret that is not text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum SecretEncoding {
    /// Padded standard base64.
    Base64,
}
