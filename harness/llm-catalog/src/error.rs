use thiserror::Error;

/// A catalog file that cannot be used. Every variant names the file; the
/// location is a line and column where the parser knows one, otherwise a key
/// path such as `providers.litellm.models."acme-finetune".reason`.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CatalogError {
    #[error("{file}:{line}:{column}: {message}")]
    Syntax {
        file: String,
        line: usize,
        column: usize,
        message: String,
    },
    #[error("{file}: {message}")]
    Unlocated { file: String, message: String },
    #[error("{file}: {path}: {message}")]
    Invalid {
        file: String,
        path: String,
        message: String,
    },
}

impl CatalogError {
    /// The name of the file the error is in, as the caller supplied it.
    pub fn file(&self) -> &str {
        match self {
            Self::Syntax { file, .. }
            | Self::Unlocated { file, .. }
            | Self::Invalid { file, .. } => file,
        }
    }

    pub(crate) fn from_yaml(file: &str, error: &serde_yaml::Error) -> Self {
        let rendered = error.to_string();
        match error.location() {
            Some(location) => {
                let suffix = format!(" at line {} column {}", location.line(), location.column());
                let message = rendered
                    .strip_suffix(&suffix)
                    .map(str::to_owned)
                    .unwrap_or(rendered);
                Self::Syntax {
                    file: file.to_owned(),
                    line: location.line(),
                    column: location.column(),
                    message,
                }
            }
            None => Self::Unlocated {
                file: file.to_owned(),
                message: rendered,
            },
        }
    }

    pub(crate) fn invalid(file: &str, path: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Invalid {
            file: file.to_owned(),
            path: path.into(),
            message: message.into(),
        }
    }
}
