use super::*;
use ::profiles::{ProfileError, ProfileStore};

pub(super) fn merge_profile_start_metadata(
    profile_metadata: Option<&BTreeMap<String, String>>,
    explicit_metadata: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut metadata = profile_metadata.cloned().unwrap_or_default();
    metadata.extend(explicit_metadata);
    metadata
}

pub(super) fn merge_profile_start_retention(
    profile_default: Option<u64>,
    explicit: Option<Option<u64>>,
) -> Option<u64> {
    explicit.unwrap_or(profile_default)
}

const DEFAULT_REVISION_LIMIT: u32 = 50;
const MAX_REVISION_LIMIT: u32 = 200;

impl GatewayAgentApi {
    pub(super) async fn create_profile_record(
        &self,
        params: ProfileCreateParams,
    ) -> Result<ProfileCreateResponse, AgentApiError> {
        self.validate_profile_model(&params.profile.document)
            .await?;
        let created_at_ms = now_ms()?;
        let profile = self
            .store
            .create_agent_profile(params.profile, created_at_ms)
            .await
            .map_err(map_profile_error)?;
        Ok(ProfileCreateResponse { profile })
    }

    pub(super) async fn read_profile_record(
        &self,
        params: ProfileReadParams,
    ) -> Result<ProfileReadResponse, AgentApiError> {
        let profile = match params.revision {
            None => self.store.read_agent_profile(&params.profile_id).await,
            Some(revision) => {
                self.store
                    .read_agent_profile_revision(&params.profile_id, revision)
                    .await
            }
        }
        .map_err(map_profile_error)?;
        Ok(ProfileReadResponse { profile })
    }

    pub(super) async fn list_profile_revision_records(
        &self,
        params: ProfileRevisionListParams,
    ) -> Result<ProfileRevisionListResponse, AgentApiError> {
        let limit = params
            .limit
            .unwrap_or(DEFAULT_REVISION_LIMIT)
            .clamp(1, MAX_REVISION_LIMIT);
        // One more tells whether there is another page.
        let mut revisions = self
            .store
            .list_agent_profile_revisions(&params.profile_id, params.before, limit + 1)
            .await
            .map_err(map_profile_error)?;
        let has_more = revisions.len() > limit as usize;
        revisions.truncate(limit as usize);
        let next_before = revisions
            .last()
            .filter(|_| has_more)
            .map(|oldest| oldest.revision);
        Ok(ProfileRevisionListResponse {
            revisions,
            next_before,
        })
    }

    pub(super) async fn list_profile_records(
        &self,
        _params: ProfileListParams,
    ) -> Result<ProfileListResponse, AgentApiError> {
        let profiles = self
            .store
            .list_agent_profiles()
            .await
            .map_err(map_profile_error)?;
        Ok(ProfileListResponse { profiles })
    }

    pub(super) async fn put_profile_record(
        &self,
        params: ProfilePutParams,
    ) -> Result<ProfilePutResponse, AgentApiError> {
        self.validate_profile_model(&params.profile.document)
            .await?;
        let saved = self
            .store
            .put_agent_profile(params.profile, params.expected_revision, now_ms()?)
            .await
            .map_err(map_profile_error)?;
        // Bots pin the profile by id: every open bot on it re-applies the
        // new revision at its controller's next idle boundary.
        if saved.added {
            self.signal_bots_for_profile(&saved.profile.profile_id)
                .await;
        }
        Ok(ProfilePutResponse {
            profile: saved.profile,
        })
    }

    pub(super) async fn delete_profile_record(
        &self,
        params: ProfileDeleteParams,
    ) -> Result<ProfileDeleteResponse, AgentApiError> {
        let profile = self
            .store
            .delete_agent_profile(&params.profile_id, now_ms()?)
            .await
            .map_err(map_profile_error)?;
        Ok(ProfileDeleteResponse { profile })
    }
}

pub(super) fn map_profile_error(error: ProfileError) -> AgentApiError {
    match error {
        ProfileError::AlreadyExists { profile_id } => {
            AgentApiError::conflict(format!("agent profile already exists: {profile_id}"))
        }
        ProfileError::NotFound { profile_id } => {
            AgentApiError::not_found(format!("agent profile not found: {profile_id}"))
        }
        error @ ProfileError::RevisionNotFound { .. } => {
            AgentApiError::not_found(error.to_string())
        }
        ProfileError::RevisionConflict {
            profile_id,
            expected,
            actual,
        } => AgentApiError::conflict(format!(
            "agent profile revision conflict for {profile_id}: expected {expected}, got {actual}"
        )),
        error @ ProfileError::Unreadable { .. } => AgentApiError::rejected(error.to_string()),
        ProfileError::InvalidInput { message } => AgentApiError::invalid_request(message),
        ProfileError::Store { message } => AgentApiError::internal(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_start_metadata_overrides_profile_defaults() {
        let profile = BTreeMap::from([
            ("campaign".to_owned(), "profile-campaign".to_owned()),
            ("owner".to_owned(), "evaluation".to_owned()),
        ]);
        let explicit = BTreeMap::from([
            ("campaign".to_owned(), "request-campaign".to_owned()),
            ("trial".to_owned(), "42".to_owned()),
        ]);

        assert_eq!(
            merge_profile_start_metadata(Some(&profile), explicit),
            BTreeMap::from([
                ("campaign".to_owned(), "request-campaign".to_owned()),
                ("owner".to_owned(), "evaluation".to_owned()),
                ("trial".to_owned(), "42".to_owned()),
            ])
        );
    }

    #[test]
    fn explicit_start_retention_overrides_or_clears_profile_default() {
        assert_eq!(merge_profile_start_retention(Some(100), None), Some(100));
        assert_eq!(merge_profile_start_retention(Some(100), Some(None)), None);
        assert_eq!(
            merge_profile_start_retention(Some(100), Some(Some(200))),
            Some(200)
        );
    }
}
