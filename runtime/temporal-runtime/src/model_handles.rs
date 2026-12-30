//! Translate only resource references. Never walk arbitrary JSON, message text,
//! external options or metadata. Resolve before validation and access checks.
use std::collections::BTreeMap;

use api::AgentApiError;
use serde_json::Value;
use store_pg::{
    HandleKind::{self, *},
    PgStore,
};
use tools::{
    agent_list::AgentDirectoryEntry,
    agents::{AgentStartArgs, EnvironmentArgs},
    universe::UniverseKind,
};

pub(crate) fn store_error(error: store_pg::PgStoreError) -> AgentApiError {
    AgentApiError::internal(format!("resource handles: {error}"))
}

pub(crate) fn universe_kind(kind: UniverseKind) -> Option<HandleKind> {
    match kind {
        UniverseKind::Environment => Some(Environment),
        UniverseKind::Workspace => Some(Workspace),
        UniverseKind::Model | UniverseKind::Profile | UniverseKind::McpServer => None,
    }
}

/// Gather one page for a single lookup per kind. Tests with in-memory stores
/// use canonical names throughout.
#[derive(Default)]
pub(crate) struct Fields<'a>(BTreeMap<HandleKind, Vec<&'a mut String>>);

impl<'a> Fields<'a> {
    pub fn add(&mut self, kind: HandleKind, id: &'a mut String) {
        self.0.entry(kind).or_default().push(id);
    }

    pub fn agent(&mut self, entry: &'a mut AgentDirectoryEntry) {
        self.add(Session, &mut entry.session_id);
        if let Some(id) = &mut entry.environment_id {
            self.add(Environment, id);
        }
    }

    pub fn settings(
        &mut self,
        environment: Option<&'a mut EnvironmentArgs>,
        config: Option<&'a mut Value>,
    ) {
        if let Some(id) = environment.and_then(|e| e.environment_id.as_mut()) {
            self.add(Environment, id);
        }
        if let Some(config) = config {
            self.config(config);
        }
    }

    pub fn document(&mut self, document: &'a mut Value) {
        if let Some(object) = document.as_object_mut() {
            for (key, value) in object {
                match key.as_str() {
                    "config" => self.config(value),
                    "environment" => self.environment(value),
                    _ => {}
                }
            }
        }
    }

    pub fn environment(&mut self, environment: &'a mut Value) {
        if let Some(Value::String(id)) = environment.get_mut("environment_id") {
            self.add(Environment, id);
        }
    }

    pub fn config(&mut self, config: &'a mut Value) {
        let Value::Object(config) = config else {
            return;
        };
        for (key, value) in config {
            match (key.as_str(), value) {
                ("universe", Value::Object(selections)) => {
                    for (key, selection) in selections {
                        let kind = match key.as_str() {
                            "environments" => Environment,
                            "workspaces" => Workspace,
                            _ => continue,
                        };
                        let Value::Array(ids) = selection else {
                            continue;
                        };
                        for id in ids {
                            if let Value::String(id) = id {
                                self.add(kind, id);
                            }
                        }
                    }
                }
                ("workspaces", workspaces) => {
                    let Some(Value::Array(attachments)) = workspaces.get_mut("attached") else {
                        continue;
                    };
                    for attachment in attachments {
                        if let Some(Value::String(id)) = attachment.get_mut("workspaceId") {
                            self.add(Workspace, id);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    pub async fn present(self, store: &PgStore) -> Result<(), AgentApiError> {
        for (kind, fields) in self.0 {
            let ids: Vec<_> = fields.iter().map(|s| s.to_string()).collect();
            let names = store
                .resource_handles(kind, &ids)
                .await
                .map_err(store_error)?;
            for field in fields {
                let handle = names.get(field).ok_or_else(|| {
                    AgentApiError::internal("missing resource handle after allocation")
                })?;
                field.clone_from(handle);
            }
        }
        Ok(())
    }

    pub async fn resolve(self, store: &PgStore) -> Result<(), AgentApiError> {
        for (kind, fields) in self.0 {
            let names: Vec<_> = fields
                .iter()
                .filter(|s| s.starts_with('@'))
                .map(|s| s.to_string())
                .collect();
            let ids = store
                .resolve_handles(kind, &names)
                .await
                .map_err(store_error)?;
            for field in fields {
                if field.starts_with('@') {
                    let id = ids.get(field).ok_or_else(|| {
                        let resource = match kind {
                            Session => "session",
                            Environment => "environment",
                            Workspace => "workspace",
                        };
                        AgentApiError::invalid_request(format!(
                            "unknown or invalid {resource} handle"
                        ))
                    })?;
                    field.clone_from(id);
                }
            }
        }
        Ok(())
    }
}

pub(crate) async fn resolve_session(
    store: Option<&PgStore>,
    id: &mut String,
) -> Result<(), AgentApiError> {
    if let Some(store) = store {
        let mut fields = Fields::default();
        fields.add(Session, id);
        fields.resolve(store).await?;
    }
    Ok(())
}

/// Called at admission and again when reading the immutable tool arguments in
/// the child activity. The workflow keeps the exact argument blob the model sent.
pub(crate) async fn resolve_start(
    store: Option<&PgStore>,
    args: &mut AgentStartArgs,
) -> Result<(), AgentApiError> {
    if let Some(store) = store {
        let mut fields = Fields::default();
        fields.settings(args.environment.as_mut(), args.config.as_mut());
        fields.resolve(store).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_declared_resource_fields_are_translated() {
        let mut document = json!({
            "environment": {"environment_id":"@e1", "directory":"@e2"},
            "config": {
                "instructions":"@s1",
                "universe":{"environments":["@e1"], "workspaces":"all", "mcpServers":["@w2"]},
                "workspaces":{"attached":[{"workspaceId":"@w2", "path":"/@w2"}]},
                "options":{"workspaces":{"attached":[{"workspaceId":"@w2"}]}}
            }
        });
        let mut fields = Fields::default();
        fields.document(&mut document);
        for (kind, fields) in fields.0 {
            for id in fields {
                *id = match kind {
                    Environment => "production",
                    Workspace => "notes",
                    Session => panic!("the document has no session reference"),
                }
                .to_owned();
            }
        }
        assert_eq!(
            document["environment"],
            json!({"environment_id":"production","directory":"@e2"})
        );
        let config = &document["config"];
        assert_eq!(config["instructions"], "@s1");
        assert_eq!(
            config["universe"],
            json!({"environments":["production"], "workspaces":"all", "mcpServers":["@w2"]})
        );
        assert_eq!(
            config["workspaces"]["attached"][0],
            json!({"workspaceId":"notes","path":"/@w2"})
        );
        assert_eq!(
            config["options"]["workspaces"]["attached"][0]["workspaceId"],
            "@w2"
        );
    }
}
