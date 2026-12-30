//! Agent profiles, and how sessions are configured.
//!
//! The wire types live in `api` so clients and gateways share one contract. This crate owns
//! the stores around them, and the rules that need no database.

mod config;
mod session_config;

use api::{
    AgentProfile, AgentProfileInput, AgentProfileRevisionSummary, AgentProfileSummary,
    ProfileDocument, ProfileId, ProfileLifecycle, SessionProfile,
};
use async_trait::async_trait;
use thiserror::Error;

pub use config::{
    ResolvedConfig, resolve_config, resolve_environment, validate_config,
    validate_environment_choice, validate_session_environment, validate_session_profile,
};
use config::{invalid, validate_text};
pub use session_config::{
    NewSessionConfig, ProfileFollowers, SessionConfigError, SessionConfigRecord,
    SessionConfigStore, SessionSource, WantedRevisions,
};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProfileError {
    #[error("agent profile already exists: {profile_id}")]
    AlreadyExists { profile_id: ProfileId },

    #[error("agent profile not found: {profile_id}")]
    NotFound { profile_id: ProfileId },

    #[error("agent profile {profile_id} has no revision {revision}")]
    RevisionNotFound {
        profile_id: ProfileId,
        revision: u64,
    },

    #[error("agent profile revision conflict for {profile_id}: expected {expected}, got {actual}")]
    RevisionConflict {
        profile_id: ProfileId,
        expected: u64,
        actual: u64,
    },

    /// The stored document is not one that this version can read. Saving the profile again
    /// replaces it.
    #[error("revision {revision} of agent profile {profile_id} cannot be read: {message}")]
    Unreadable {
        profile_id: ProfileId,
        revision: u64,
        message: String,
    },

    /// A profile, a configuration or an environment that breaks a rule.
    #[error("{message}")]
    InvalidInput { message: String },

    #[error("agent profile store failure: {message}")]
    Store { message: String },
}

/// The current revision after a save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedAgentProfile {
    pub profile: AgentProfile,
    /// Whether the save added this revision.
    pub added: bool,
}

#[async_trait]
pub trait ProfileStore: Send + Sync {
    /// Refuses an ID that is in use. One whose profile was deleted continues its numbering.
    async fn create_agent_profile(
        &self,
        profile: AgentProfileInput,
        now_ms: i64,
    ) -> Result<AgentProfile, ProfileError>;

    /// Save the whole document as a new revision. If nothing in it changed, the current
    /// revision stays. `expected_revision` is checked only if the profile exists; `None`
    /// saves unconditionally.
    async fn put_agent_profile(
        &self,
        profile: AgentProfileInput,
        expected_revision: Option<u64>,
        now_ms: i64,
    ) -> Result<SavedAgentProfile, ProfileError>;

    /// The current revision. A deleted profile is not found.
    async fn read_agent_profile(
        &self,
        profile_id: &ProfileId,
    ) -> Result<AgentProfile, ProfileError>;

    /// One revision, also of a profile that was deleted since.
    async fn read_agent_profile_revision(
        &self,
        profile_id: &ProfileId,
        revision: u64,
    ) -> Result<AgentProfile, ProfileError>;

    /// The document for a session that starts to use `profile`: the revision it names, else
    /// the current one. A deleted profile is not found, whichever revision is named.
    async fn read_session_profile(
        &self,
        profile: &SessionProfile,
    ) -> Result<AgentProfile, ProfileError> {
        validate_session_profile(profile)?;
        let current = self.read_agent_profile(&profile.profile_id).await?;
        match profile.revision {
            Some(revision) if revision != current.revision => {
                self.read_agent_profile_revision(&profile.profile_id, revision)
                    .await
            }
            _ => Ok(current),
        }
    }

    async fn list_agent_profiles(&self) -> Result<Vec<AgentProfileSummary>, ProfileError>;

    /// Newest first, also of a profile that was deleted since. `before` leaves out that
    /// revision and later ones.
    async fn list_agent_profile_revisions(
        &self,
        profile_id: &ProfileId,
        before: Option<u64>,
        limit: u32,
    ) -> Result<Vec<AgentProfileRevisionSummary>, ProfileError>;

    /// Hide the profile. Its revisions stay for the sessions that use them.
    async fn delete_agent_profile(
        &self,
        profile_id: &ProfileId,
        now_ms: i64,
    ) -> Result<AgentProfile, ProfileError>;
}

pub trait AgentProfileInputExt {
    /// Whether saving this would change nothing in `current`.
    fn is_same_as(&self, current: &AgentProfile) -> bool;

    fn into_record(
        self,
        revision: u64,
        created_at_ms: i64,
        updated_at_ms: i64,
    ) -> Result<AgentProfile, ProfileError>;
}

impl AgentProfileInputExt for AgentProfileInput {
    fn is_same_as(&self, current: &AgentProfile) -> bool {
        self.display_name == current.display_name
            && self.description == current.description
            && self.document == current.document
    }

    fn into_record(
        self,
        revision: u64,
        created_at_ms: i64,
        updated_at_ms: i64,
    ) -> Result<AgentProfile, ProfileError> {
        let profile = AgentProfile {
            profile_id: self.profile_id,
            display_name: self.display_name,
            description: self.description,
            revision,
            document: self.document,
            created_at_ms,
            updated_at_ms,
        };
        profile.validate()?;
        Ok(profile)
    }
}

pub trait AgentProfileExt {
    fn validate(&self) -> Result<(), ProfileError>;
}

impl AgentProfileExt for AgentProfile {
    fn validate(&self) -> Result<(), ProfileError> {
        validate_nonempty_optional("displayName", self.display_name.as_deref())?;
        validate_nonempty_optional("description", self.description.as_deref())?;
        if self.revision == 0 {
            return Err(ProfileError::InvalidInput {
                message: "revision must be greater than zero".to_owned(),
            });
        }
        validate_nonnegative_i64("createdAtMs", self.created_at_ms)?;
        validate_nonnegative_i64("updatedAtMs", self.updated_at_ms)?;
        if self.updated_at_ms < self.created_at_ms {
            return Err(ProfileError::InvalidInput {
                message: "updatedAtMs must be >= createdAtMs".to_owned(),
            });
        }
        validate_profile_document(&self.document)
    }
}

pub fn validate_profile_document(document: &ProfileDocument) -> Result<(), ProfileError> {
    let ProfileDocument {
        config,
        environment,
        metadata,
        lifecycle,
    } = document;
    validate_config(config)?;
    if let Some(environment) = environment {
        validate_environment_choice(config, environment)?;
    }
    environment_protocol::metadata::validate_caller_metadata(metadata)
        .map_err(|error| invalid(format!("invalid metadata: {error}")))?;
    if let Some(ProfileLifecycle {
        delete_after_close_ms: Some(delete_after_close_ms),
    }) = lifecycle
        && !(1..=api::MAX_SESSION_DELETE_AFTER_CLOSE_MS).contains(delete_after_close_ms)
    {
        return Err(invalid(format!(
            "lifecycle.deleteAfterCloseMs must be 1..={}",
            api::MAX_SESSION_DELETE_AFTER_CLOSE_MS
        )));
    }
    Ok(())
}

fn validate_nonempty_optional(name: &str, value: Option<&str>) -> Result<(), ProfileError> {
    value.map_or(Ok(()), |value| validate_text(name, value))
}

fn validate_nonnegative_i64(name: &str, value: i64) -> Result<(), ProfileError> {
    if value < 0 {
        return Err(ProfileError::InvalidInput {
            message: format!("{name} must be nonnegative"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn input_into_record_stamps_registry_metadata() {
        let input = AgentProfileInput {
            profile_id: ProfileId::new("support"),
            display_name: Some("Support".to_owned()),
            description: None,
            document: ProfileDocument::default(),
        };
        let record = input.clone().into_record(1, 42, 42).unwrap();

        assert_eq!(record.profile_id.as_str(), "support");
        assert_eq!(record.revision, 1);
        assert_eq!(record.created_at_ms, 42);
        assert_eq!(record.updated_at_ms, 42);

        assert!(input.is_same_as(&record));
        let mut renamed = input.clone();
        renamed.display_name = None;
        assert!(!renamed.is_same_as(&record));
        let mut described = input.clone();
        described.description = Some("Answers customers".to_owned());
        assert!(!described.is_same_as(&record));
        let mut changed = input;
        changed.document.metadata = BTreeMap::from([("team".to_owned(), "a".to_owned())]);
        assert!(!changed.is_same_as(&record));
    }

    fn document(value: Value) -> ProfileDocument {
        serde_json::from_value(value).expect("profile document")
    }

    #[test]
    fn a_profile_adds_its_own_rules_to_those_of_a_config() {
        for valid in [
            json!({}),
            json!({"environmentUse": {"access": "exec"}, "environment": {"environmentId": "build", "directory": "shop"}}),
            json!({"environmentUse": {"access": "exec"}, "environment": {"directory": "shop"}}),
            json!({"metadata": {"campaign": "release-42"}}),
            json!({"lifecycle": {}}),
            json!({"lifecycle": {"deleteAfterCloseMs": 1}}),
            json!({"lifecycle": {"deleteAfterCloseMs": api::MAX_SESSION_DELETE_AFTER_CLOSE_MS}}),
        ] {
            validate_profile_document(&document(valid.clone()))
                .unwrap_or_else(|error| panic!("{valid}: {error}"));
        }
        for (wrong, named) in [
            (
                json!({"tools": {"codeMode": {"maxToolCalls": 0}}}),
                "maxToolCalls",
            ),
            (
                json!({"environment": {"environmentId": "build"}}),
                "environmentUse",
            ),
            (
                json!({"workspaces": {}, "environment": {"environmentId": "build"}}),
                "environmentUse",
            ),
            (
                json!({"environmentUse": {"access": "exec"}, "environment": {}}),
                "environmentId",
            ),
            (
                json!({"metadata": {"lightspeed.internal": "value"}}),
                "invalid metadata",
            ),
            (
                json!({"lifecycle": {"deleteAfterCloseMs": 0}}),
                "deleteAfterCloseMs",
            ),
            (
                json!({"lifecycle": {"deleteAfterCloseMs": api::MAX_SESSION_DELETE_AFTER_CLOSE_MS + 1}}),
                "deleteAfterCloseMs",
            ),
        ] {
            match validate_profile_document(&document(wrong.clone())) {
                Err(ProfileError::InvalidInput { message }) if message.contains(named) => {}
                other => panic!("{wrong}: {other:?}"),
            }
        }
    }
}
