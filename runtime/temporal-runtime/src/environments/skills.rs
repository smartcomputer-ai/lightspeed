//! Workflow activity discovery at eligible idle boundaries. Never wakes a machine.
use crate::environments::sources::{Discovery, PhaseTimer};
use harness::{
    ContextEntryInput, CoreAgentCommand, SessionId,
    storage::{BlobStore, BlobStoreError},
};
use std::{
    collections::BTreeMap,
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tools::skills::environment::*;

// An optimization only: losing/evicting this cache forces a full scan. A
// cached catalog contributes only the roots the environment confirms
// unchanged by their fingerprints.
static OBSERVATIONS: OnceLock<Mutex<BTreeMap<String, EnvironmentSkillCatalog>>> = OnceLock::new();
fn observations() -> &'static Mutex<BTreeMap<String, EnvironmentSkillCatalog>> {
    OBSERVATIONS.get_or_init(Default::default)
}

pub(crate) async fn refresh(
    blobs: &dyn BlobStore,
    discovery: &mut Discovery<'_>,
    session_id: &SessionId,
    current: Option<&ContextEntryInput>,
) -> Result<Option<CoreAgentCommand>, BlobStoreError> {
    // Only runtime-owned entries are refreshed. Public controller entries are independent.
    if current.is_some_and(|entry| {
        !entry
            .origin
            .as_deref()
            .is_some_and(|origin| origin.starts_with("runtime.environment:"))
    }) {
        return Ok(None);
    }
    let Some((machine, _)) = discovery.machine.filter(|(_, granted)| granted.skills) else {
        return Ok(tools::catalog::clear_catalog_command(
            current,
            ENVIRONMENT_SKILL_CATALOG_CONTEXT_KEY,
        ));
    };
    let environment_id = machine.environment_id.as_str();
    let scope = serde_json::to_string(machine).expect("serialize discovery scope");
    let attempt = async {
        let connection = discovery
            .connection()
            .await
            .map_err(|error| error.to_string())?;
        let query = tools::environment::sources::scan_query(&connection.places.folders, "skills")?;
        let cache_key = serde_json::to_string(&(session_id, machine, &connection.identity, &query))
            .map_err(|e| e.to_string())?;
        let cached = observations()
            .lock()
            .expect("observation lock")
            .get(&cache_key)
            .cloned();
        let mut catalog = {
            let _timer = PhaseTimer::new("skills_scan");
            let mut cached_query = query.clone();
            if let Some(previous) = &cached {
                apply_cached_fingerprints(&mut cached_query, previous);
            }
            let scan = connection.scan(cached_query).await?;
            match environment_skill_catalog(environment_id, &scan, cached.as_ref()) {
                Ok(catalog) => catalog,
                // A root answered unchanged against an observation the
                // catalog cannot reuse: observe every root in full.
                Err(_) if cached.is_some() => {
                    let scan = connection.scan(query.clone()).await?;
                    environment_skill_catalog(environment_id, &scan, None)?
                }
                Err(error) => return Err(error),
            }
        };
        let mut cache = observations().lock().expect("observation lock");
        if cache.len() >= 128 {
            cache.clear();
        }
        cache.insert(cache_key, catalog.clone());
        // The cache keeps all of them, because the first one may go away.
        let roots: Vec<_> = query.roots.iter().map(|root| root.path.as_str()).collect();
        keep_first_of_each_name(&mut catalog, &roots);
        catalog.incomplete = connection
            .places
            .incomplete
            .iter()
            .map(|folder| folder.as_str().to_owned())
            .collect();
        Ok::<_, String>(catalog)
    };
    let mut catalog = match tokio::time::timeout(Duration::from_secs(4), attempt).await {
        Ok(Ok(catalog)) => catalog,
        failure => {
            discovery.discard_connection();
            tracing::debug!(?failure, %environment_id, "environment skill discovery unavailable");
            unavailable_observation(blobs, current, environment_id, &scope).await?
        }
    };
    catalog.discovery_scope = Some(scope);
    catalog.handle = discovery.environment_handle.clone();
    let _timer = PhaseTimer::new("skills_publication");
    publish_environment_skill_catalog(blobs, current, &catalog).await
}

/// Only the first skill with a name counts, in the order of `roots`.
fn keep_first_of_each_name(catalog: &mut EnvironmentSkillCatalog, roots: &[&str]) {
    catalog
        .skills
        .sort_by_cached_key(|skill| roots.iter().position(|root| *root == skill.root));
    let mut first = BTreeMap::new();
    let warnings = &mut catalog.warnings;
    catalog.skills.retain(|skill| {
        let kept = first
            .entry(skill.name.clone())
            .or_insert_with(|| skill.skill_doc_path.clone());
        let is_first = *kept == skill.skill_doc_path;
        if !is_first {
            warnings.push(format!(
                "{}: {} is not used, because {kept} has the same name",
                skill.root, skill.skill_doc_path
            ));
        }
        is_first
    });
}

async fn unavailable_observation(
    blobs: &dyn BlobStore,
    current: Option<&ContextEntryInput>,
    environment_id: &str,
    scope: &str,
) -> Result<EnvironmentSkillCatalog, BlobStoreError> {
    let previous = match current.and_then(|entry| entry.provenance_ref.as_ref()) {
        Some(reference) => {
            serde_json::from_slice::<EnvironmentSkillCatalog>(&blobs.read_bytes(reference).await?)
                .ok()
        }
        None => None,
    };
    let mut catalog = previous
        .filter(|catalog| {
            catalog.environment_id == environment_id
                && catalog.discovery_scope.as_deref() == Some(scope)
                && catalog.availability != EnvironmentSkillAvailability::Unavailable
        })
        .unwrap_or_else(|| EnvironmentSkillCatalog::unavailable(environment_id));
    if catalog.availability != EnvironmentSkillAvailability::Unavailable {
        catalog.availability = EnvironmentSkillAvailability::Stale;
    }
    let warning = "Environment skill discovery unavailable; retry discovery when the environment is reachable.".to_owned();
    if !catalog.warnings.contains(&warning) {
        catalog.warnings.push(warning);
    }
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::storage::InMemoryBlobStore;

    #[test]
    fn the_first_skill_with_a_name_counts() {
        let skill = |root: &str, folder: &str, name: &str| EnvironmentSkill {
            root: root.into(),
            skill_id: tools::skills::SkillId::new(folder),
            name: name.into(),
            description: "A skill".into(),
            short_description: None,
            skill_dir_path: format!("{root}/{folder}"),
            skill_doc_path: format!("{root}/{folder}/SKILL.md"),
        };
        let mut catalog = EnvironmentSkillCatalog::unavailable("machine");
        catalog.skills = vec![
            skill("/home", "review", "review"),
            skill("/home", "test", "test"),
            skill("/work", "a", "review"),
            skill("/work", "b", "review"),
        ];
        keep_first_of_each_name(&mut catalog, &["/work", "/home"]);
        let kept: Vec<_> = catalog
            .skills
            .iter()
            .map(|skill| skill.skill_dir_path.as_str())
            .collect();
        assert_eq!(kept, ["/work/a", "/home/test"]);
        assert_eq!(catalog.warnings.len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_discovery_preserves_only_the_same_persisted_scope() {
        let blobs = InMemoryBlobStore::new();
        let mut catalog = EnvironmentSkillCatalog::unavailable("machine");
        catalog.availability = EnvironmentSkillAvailability::Available;
        catalog.discovery_scope = Some("configured roots".into());
        catalog.skills.push(EnvironmentSkill {
            root: "/skills".into(),
            skill_id: tools::skills::SkillId::new("internal-id"),
            name: "review".into(),
            description: "Review changes".into(),
            short_description: None,
            skill_dir_path: "/skills/review".into(),
            skill_doc_path: "/skills/review/SKILL.md".into(),
        });
        let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
            publish_environment_skill_catalog(&blobs, None, &catalog)
                .await
                .unwrap()
        else {
            panic!("initial publication")
        };
        // Reads durable provenance, without requiring the process-local scan cache.
        let stale = unavailable_observation(&blobs, Some(&entry), "machine", "configured roots")
            .await
            .unwrap();
        assert_eq!(stale.availability, EnvironmentSkillAvailability::Stale);
        assert_eq!(stale.skills, catalog.skills);
        let Some(CoreAgentCommand::UpsertContext { entry: updated, .. }) =
            publish_environment_skill_catalog(&blobs, Some(&entry), &stale)
                .await
                .unwrap()
        else {
            panic!("diagnostics update")
        };
        assert_eq!(entry.content, updated.content);
        let repeated =
            unavailable_observation(&blobs, Some(&updated), "machine", "configured roots")
                .await
                .unwrap();
        assert_eq!(repeated, stale);
        assert!(
            publish_environment_skill_catalog(&blobs, Some(&updated), &repeated)
                .await
                .unwrap()
                .is_none()
        );
        for (environment, scope) in [
            ("other", "configured roots"),
            ("machine", "different roots"),
        ] {
            let unavailable = unavailable_observation(&blobs, Some(&entry), environment, scope)
                .await
                .unwrap();
            assert_eq!(
                unavailable.availability,
                EnvironmentSkillAvailability::Unavailable
            );
            assert!(unavailable.skills.is_empty());
        }
        let text = blobs.read_text(&entry.content.content_ref).await.unwrap();
        assert!(!text.contains("internal-id"));
        assert!(!text.contains("skill_dir_path"));
        assert!(text.contains("path: /skills/review/SKILL.md"));
    }
}
