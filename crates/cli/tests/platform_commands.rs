//! Native Platform commands use the shared route contract and explicit secret outputs.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    process::{Command, Output},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// The universe that exists before a test runs.
const EXISTING: &str = "00000000-0000-0000-0000-000000000002";
/// A shared vault the existing universe uses.
const SHARED_VAULT: &str = "00000000-0000-0000-0000-0000000000aa";

fn credential_view(id: &str, vault: &str) -> Value {
    json!({"credentialId":id,"vault":vault,"providerId":"static","providerKind":"staticToken","exposure":"brokered","createdBy":{"kind":"local"},"audience":"https://tracker.example.com","hasSecret":true,"hasRefreshToken":false,"status":"active","leaseCount":0,"createdAtMs":1,"updatedAtMs":1})
}

/// The existing universe's MCP server, whose header credential is in the
/// shared vault.
fn tracker_server() -> Value {
    json!({
        "serverId": "tracker", "serverUrl": "https://tracker.example.com/mcp",
        "defaultServerLabel": "tracker", "execution": "runtime", "exposure": "inject",
        "approval": "never", "allowPrivateNetwork": false, "authPolicy": {"type": "none"},
        "status": "active",
        "headers": {"x-api-key": {"type":"credential","credentialId":"tracker-token","vault":SHARED_VAULT}},
        "revision": 1, "createdAtMs": 1, "updatedAtMs": 1,
    })
}

/// What declarative documents create, kept across the commands of a test.
#[derive(Default)]
struct State {
    organizations: Vec<Value>,
    apps: std::collections::BTreeMap<(String, String), Value>,
    service_users: Vec<Value>,
    universes: Vec<Value>,
    policies: std::collections::BTreeMap<String, Value>,
    grants: Vec<Value>,
    /// Declared keys: (service user ID, key name) to the last put.
    keys: std::collections::BTreeMap<(String, String), Value>,
    /// Shared vaults created through the runtime passthrough.
    vaults: Vec<Value>,
    /// The credentials of each shared vault, by vault ID.
    vault_credentials: std::collections::BTreeMap<String, Vec<Value>>,
    /// The rules of each shared vault, by vault ID, as the Platform views them.
    rules: std::collections::BTreeMap<String, Vec<Value>>,
    /// The offered vaults the existing universe chose, by ID, in order.
    choices: Vec<String>,
    /// Templates as the Platform views them.
    templates: Vec<Value>,
    /// The offered templates the existing universe links:
    /// `{ templateId, takeOver }`.
    template_choices: Vec<Value>,
    /// The resources templates and the universe document own in the
    /// existing universe.
    owned: Vec<Value>,
    /// The universe documents the Platform stores, by universe id:
    /// `{ content, starter, contentHash, updatedAt }`.
    documents: std::collections::BTreeMap<String, Value>,
    /// The credentials of the existing universe's own vault besides
    /// `own-token`, with the secret last set: `{ view, secret }`.
    own_credentials: Vec<Value>,
    /// The blobs each universe holds, by the reference a request names it
    /// with (the template store's included), as a runtime checks them.
    blobs: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    /// The snapshots committed in each universe.
    snapshots: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
}

/// The organization of the existing universe.
const EXISTING_ORGANIZATION: &str = "organization-a";

/// A shared vault that refuses to be detached: the existing universe still
/// refers to it.
const IN_USE_VAULT: &str = "in-use";

impl State {
    fn vault(&self, reference: &str) -> Option<&Value> {
        self.vaults
            .iter()
            .find(|vault| vault["vaultId"] == reference || vault["handle"] == reference)
    }

    /// The vault's mode for the existing universe under `rules`, as the
    /// Platform decides it: required wins over offered.
    fn existing_mode(rules: &[Value]) -> Option<&'static str> {
        let reaching: Vec<&Value> = rules
            .iter()
            .filter(|rule| {
                rule["scope"] == "deployment"
                    || (rule["scope"] == "organization"
                        && rule["organizationId"] == EXISTING_ORGANIZATION)
            })
            .collect();
        if reaching.iter().any(|rule| rule["mode"] == "required") {
            Some("required")
        } else if reaching.is_empty() {
            None
        } else {
            Some("offered")
        }
    }

    fn mode_under(
        rules: &std::collections::BTreeMap<String, Vec<Value>>,
        vault_id: &str,
    ) -> Option<&'static str> {
        Self::existing_mode(rules.get(vault_id).map_or(&[][..], Vec::as_slice))
    }

    /// The existing universe's shared vaults under `rules`: the chosen
    /// offered ones in order, then the required ones.
    fn existing_list(&self, rules: &std::collections::BTreeMap<String, Vec<Value>>) -> Vec<String> {
        let chosen = self
            .choices
            .iter()
            .filter(|id| Self::mode_under(rules, id) == Some("offered"))
            .cloned();
        let required = self
            .vaults
            .iter()
            .filter_map(|vault| vault["vaultId"].as_str())
            .filter(|id| Self::mode_under(rules, id) == Some("required"))
            .map(str::to_owned);
        chosen.chain(required).collect()
    }

    fn template(&self, reference: &str) -> Option<&Value> {
        self.templates
            .iter()
            .find(|template| template["id"] == reference || template["handle"] == reference)
    }

    /// A template's mode for the existing universe, as its rules decide it.
    fn template_mode(template: &Value) -> Option<&'static str> {
        Self::existing_mode(template["rules"].as_array().map_or(&[][..], Vec::as_slice))
    }

    /// Whether the template is linked to the existing universe, under the
    /// existing universe's choices.
    fn linked(&self, template: &Value) -> bool {
        match Self::template_mode(template) {
            Some("required") => true,
            Some(_) => self
                .template_choices
                .iter()
                .any(|choice| choice["templateId"] == template["id"]),
            None => false,
        }
    }

    /// What `platform/universes/templates/read` returns for the existing
    /// universe.
    fn existing_templates(&self) -> Value {
        let entries: Vec<Value> = self
            .templates
            .iter()
            .filter_map(|template| {
                let mode = Self::template_mode(template)?;
                let choice = self
                    .template_choices
                    .iter()
                    .find(|choice| choice["templateId"] == template["id"]);
                Some(json!({
                    "templateId": template["id"], "handle": template["handle"],
                    "displayName": template["displayName"], "description": template["description"],
                    "tags": template["tags"], "metadata": template["metadata"],
                    "mode": mode, "scope": "deployment", "linked": self.linked(template),
                    "takeOver": choice.is_some_and(|choice| choice["takeOver"] == true),
                    "starter": false, "link": null,
                }))
            })
            .collect();
        json!({ "templates": entries, "resources": self.owned })
    }

    /// What linking a template to the existing universe would write: a
    /// server the universe already has is held by a resource no template
    /// owns.
    fn template_plan(template: &Value, link: &str) -> Value {
        let entries: Vec<Value> = template["content"]["mcpServers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|server| {
                let held = server["serverId"] == "tracker";
                json!({
                    "kind": "mcpServer", "resourceId": server["serverId"],
                    "action": if held { "skip" } else { "create" },
                    "heldByTemplate": null,
                })
            })
            .collect();
        json!({
            "universeId": EXISTING, "handle": "existing-work", "organizationId": EXISTING_ORGANIZATION,
            "templateId": template["id"], "templateHandle": template["handle"],
            "link": link, "entries": entries, "dependents": [], "missingVaults": [],
        })
    }

    /// The resources a template linked to the existing universe owns once
    /// it is applied: every server but the one the universe already has.
    fn claim(&mut self, template: &Value) {
        self.owned
            .retain(|resource| resource["templateId"] != template["id"]);
        if !self.linked(template) {
            return;
        }
        for server in template["content"]["mcpServers"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if server["serverId"] != "tracker" {
                self.owned.push(json!({
                    "kind": "mcpServer", "resourceId": server["serverId"], "path": "", "owner": "template",
                    "templateId": template["id"], "templateHandle": template["handle"],
                    "templateDisplayName": template["displayName"],
                }));
            }
        }
    }

    /// The existing universe's own credentials, as `credentials/list`
    /// views them.
    fn own_credential_views(&self) -> Vec<Value> {
        std::iter::once(credential_view("own-token", EXISTING))
            .chain(
                self.own_credentials
                    .iter()
                    .map(|credential| credential["view"].clone()),
            )
            .collect()
    }

    /// Put a universe document as the Platform does, at a stage or whole:
    /// a plan of each entry, and for a write the stored document, the
    /// ownership rows and the apply report. The existing universe has the
    /// MCP server `tracker` and the credential `own-token` of its own, which
    /// the document takes over, and a template-owned id is skipped.
    /// The first snapshot `content`'s workspaces name that none of
    /// `universes` holds.
    fn missing_snapshot(&self, universes: &[&str], content: &Value) -> Option<String> {
        content["workspaces"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|workspace| workspace["snapshotRef"].as_str())
            .find(|snapshot| {
                !universes.iter().any(|universe| {
                    self.snapshots
                        .get(*universe)
                        .is_some_and(|held| held.contains(*snapshot))
                })
            })
            .map(str::to_owned)
    }

    fn put_document(&mut self, universe: &str, body: &Value) -> Value {
        const SECTIONS: [(&str, &str, &str); 4] = [
            ("credentials", "credential", "credentialId"),
            ("mcpServers", "mcpServer", "serverId"),
            ("profiles", "profile", "profileId"),
            ("workspaces", "workspace", "workspaceId"),
        ];
        let content = &body["content"];
        let starter = body["starter"] == true;
        let stage = body["stage"].as_str();
        let stored = self.documents.get(universe).cloned();
        let document_id = format!("doc-{universe}");
        let stored_entry = |section: &str, field: &str, id: &Value| {
            stored.as_ref().and_then(|stored| {
                stored["content"][section]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|entry| entry[field] == *id)
                    .cloned()
            })
        };
        let mut entries = Vec::new();
        let mut wanted = Vec::new();
        for (section, kind, field) in SECTIONS {
            for entry in content[section].as_array().into_iter().flatten() {
                let id = entry[field].clone();
                let owner = self
                    .owned
                    .iter()
                    .find(|row| row["kind"] == kind && row["resourceId"] == id)
                    .cloned();
                let exists = (kind == "mcpServer" && id == "tracker" && universe == EXISTING)
                    || (kind == "credential"
                        && universe == EXISTING
                        && self
                            .own_credential_views()
                            .iter()
                            .any(|view| view["credentialId"] == id));
                let (action, held) = match &owner {
                    Some(row) if row["owner"] == "template" => {
                        ("skip", row["templateHandle"].clone())
                    }
                    Some(_) if stored_entry(section, field, &id).as_ref() == Some(entry) => {
                        ("unchanged", Value::Null)
                    }
                    Some(_) => ("update", Value::Null),
                    None if exists && starter => ("present", Value::Null),
                    None if exists => ("takeOver", Value::Null),
                    None => ("create", Value::Null),
                };
                entries.push(json!({ "kind": kind, "resourceId": id, "action": action, "heldByTemplate": held }));
                if action != "skip" {
                    wanted.push((kind, id, entry.clone()));
                }
            }
        }
        for row in &self.owned {
            let Some((section, _, field)) =
                SECTIONS.iter().find(|(_, kind, _)| row["kind"] == *kind)
            else {
                continue;
            };
            if row["owner"] == "document"
                && row["templateId"] == document_id
                && content.get(*section).is_some()
                && !content[*section]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|entry| entry[*field] == row["resourceId"])
            {
                entries.push(json!({ "kind": row["kind"], "resourceId": row["resourceId"], "action": "remove" }));
            }
        }
        let plan = json!({
            "universeId": universe, "handle": "existing-work", "organizationId": EXISTING_ORGANIZATION,
            "templateId": stored.as_ref().map(|_| document_id.clone()), "templateHandle": format!("universe-document:{universe}"),
            "link": if starter { "copied" } else { "kept" }, "entries": entries, "dependents": [], "missingVaults": [],
        });
        let link = |report: Value| {
            json!({
                "universeId": universe, "universeHandle": "existing-work", "organizationId": EXISTING_ORGANIZATION,
                "templateId": document_id, "templateHandle": "the universe document", "mode": "required",
                "takeOver": true, "starter": starter, "status": if starter { "copied" } else { "applied" },
                "upToDate": true, "appliedAt": null, "nextAttemptAt": null, "attempts": 1, "report": report,
            })
        };
        if body["dryRun"] == true {
            return json!({ "plan": plan, "link": stored.as_ref().map(|_| link(Value::Null)) });
        }
        self.documents.insert(
            universe.to_owned(),
            json!({ "content": content, "starter": starter, "contentHash": content.to_string().len().to_string(), "updatedAt": "2026-12-10T00:00:00Z" }),
        );
        let in_stage = |kind: &str| match stage {
            Some("credentials") => kind == "credential",
            Some(_) => kind != "credential",
            None => true,
        };
        let mut outcomes = Vec::new();
        for entry in plan["entries"].as_array().unwrap() {
            let kind = entry["kind"].as_str().unwrap();
            let removes = entry["action"] == "remove";
            if !(if removes {
                stage != Some("credentials")
            } else {
                in_stage(kind)
            }) {
                continue;
            }
            let outcome = match entry["action"].as_str().unwrap() {
                "create" => "created",
                "update" => "updated",
                "takeOver" => "takenOver",
                "skip" => "skipped",
                "remove" => "removed",
                "present" => "present",
                _ => "unchanged",
            };
            outcomes.push(json!({ "kind": kind, "resourceId": entry["resourceId"], "outcome": outcome, "heldByTemplate": entry["heldByTemplate"] }));
        }
        // What the stage wrote is owned; what it removed, and the sections
        // the document leaves out, are released.
        for (kind, id, entry) in &wanted {
            if !in_stage(kind) {
                continue;
            }
            if *kind == "credential"
                && universe == EXISTING
                && !self
                    .own_credential_views()
                    .iter()
                    .any(|view| view["credentialId"] == *id)
            {
                let mut view = credential_view(id.as_str().unwrap(), EXISTING);
                for (field, value) in entry.as_object().unwrap() {
                    view[field] = value.clone();
                }
                view["hasSecret"] = json!(false);
                self.own_credentials
                    .push(json!({ "view": view, "secret": null }));
            }
            self.owned.retain(|row| {
                !(row["kind"] == *kind && row["resourceId"] == *id && row["owner"] == "document")
            });
            if !starter {
                self.owned.push(json!({
                    "kind": kind, "resourceId": id, "path": "", "owner": "document",
                    "templateId": document_id, "templateHandle": "the universe document", "templateDisplayName": null,
                }));
            }
        }
        if stage != Some("credentials") {
            self.owned.retain(|row| {
                if row["owner"] != "document" || row["templateId"] != document_id {
                    return true;
                }
                let Some((section, _, field)) =
                    SECTIONS.iter().find(|(_, kind, _)| row["kind"] == *kind)
                else {
                    return true;
                };
                !starter
                    && content[*section].as_array().is_some_and(|entries| {
                        entries
                            .iter()
                            .any(|entry| entry[*field] == row["resourceId"])
                    })
            });
        }
        let report = json!({ "hash": "h", "startedAt": "2026-12-10T00:00:00Z", "finishedAt": "2026-12-10T00:00:00Z", "entries": outcomes });
        json!({ "plan": plan, "link": link(report) })
    }

    /// What `platform/universes/vaults/read` returns for the existing universe.
    fn existing_entries(&self) -> Vec<Value> {
        let list = self.existing_list(&self.rules);
        let mut entries: Vec<Value> = Vec::new();
        for vault in &self.vaults {
            let id = vault["vaultId"].as_str().unwrap();
            let Some(mode) = Self::mode_under(&self.rules, id) else {
                continue;
            };
            let position = list.iter().position(|listed| listed == id);
            entries.push(json!({
                "vaultId": id, "handle": vault["handle"], "displayName": vault["displayName"],
                "mode": mode, "scope": "deployment",
                "chosen": mode == "offered" && self.choices.iter().any(|chosen| chosen == id),
                "attached": position.is_some(),
                "position": position.map(|position| position + 1),
            }));
        }
        entries.sort_by_key(|entry| {
            (
                entry["position"].as_u64().unwrap_or(u64::MAX),
                entry["handle"].as_str().unwrap().to_owned(),
            )
        });
        entries
    }
}

/// Organizations, service users, and the universes, policies and grants that
/// documents declare. `None` leaves the request to the fixed routes.
/// What `platform/universes/environment-providers/read` reports of the
/// existing universe when it chose `chosen`.
fn provider_entries(chosen: &[&str]) -> Value {
    let offered = |id: &str| json!({"providerId": id, "displayName": null, "scope": "deployment", "mode": "offered", "chosen": chosen.contains(&id), "attached": chosen.contains(&id)});
    json!([
        offered("incus"),
        offered("gpu"),
        {"providerId": "pods", "displayName": "Pods", "scope": "organization", "mode": "required", "chosen": false, "attached": true},
    ])
}

fn stateful(state: &mut State, method: &str, path: &str, body: &Value) -> Option<(u16, Value)> {
    let not_found = || {
        (
            404,
            json!({"type":"about:blank","title":"Not found","detail":"not found","status":404,"kind":"notFound"}),
        )
    };
    let parts: Vec<&str> = path.trim_start_matches("/api/v1/").split('/').collect();
    match (method, parts.as_slice()) {
        ("POST", ["organizations", "enroll"]) => {
            let id = format!("org-{}", body["handle"].as_str()?);
            if state.organizations.iter().any(|org| org["id"] == id) {
                return Some((200, json!({"organizationId":id, "enrolled":false})));
            }
            stateful(state, "POST", "/api/v1/platform/organizations", body)?;
            Some((201, json!({"organizationId":id, "enrolled":true})))
        }
        (
            "PUT",
            [
                "platform",
                "organizations",
                org,
                "service-users",
                user,
                "federated-credentials",
            ],
        ) => {
            let service = state
                .service_users
                .iter_mut()
                .find(|s| s["id"] == *user && s["organizationId"] == *org)?;
            let entries = service
                .as_object_mut()?
                .entry("federatedCredentials")
                .or_insert(json!([]))
                .as_array_mut()?;
            entries.retain(|e| e["issuer"] != body["issuer"] || e["subject"] != body["subject"]);
            entries.push(body.clone());
            Some((200, json!({"credential":body})))
        }
        ("GET", ["platform", "organizations"]) => Some((
            200,
            json!({"organizations": state.organizations, "canCreate": true}),
        )),
        ("PUT", ["platform", "organizations", "personal"]) => {
            let handle = body["handle"].as_str()?;
            if body["personal"]["userId"] == "existing"
                || body["personal"]["externalId"] == "directory-existing"
            {
                return Some((
                    200,
                    json!({"organizationId":"org-original", "handle":"personal-original", "created":false}),
                ));
            }
            if let Some(existing) = state
                .organizations
                .iter()
                .find(|org| org["handle"] == handle || org["person"] == body["personal"])
            {
                if existing["person"] != body["personal"] {
                    return Some((
                        409,
                        json!({"type":"about:blank","title":"Conflict","status":409,"kind":"conflict","detail":"personal owner mismatch"}),
                    ));
                }
                return Some((
                    200,
                    json!({"organizationId":existing["id"], "handle":existing["handle"], "created":false}),
                ));
            }
            let mut id = Value::Null;
            if body["dryRun"] != true {
                id = json!(format!("org-{handle}"));
                state.organizations.push(
                    json!({"id":id, "handle":handle, "personal":true, "person":body["personal"]}),
                );
            }
            Some((
                200,
                json!({"organizationId":id,"handle":handle,"created":true}),
            ))
        }
        ("POST", ["platform", "organizations"]) => {
            let organization = json!({
                "id": format!("org-{}", body["handle"].as_str().unwrap()), "handle": body["handle"], "name": body["name"], "personal": false,
                "baseUniverseRole": body.get("baseUniverseRole").cloned().unwrap_or(json!("viewer")),
                "defaultProtected": body.get("defaultProtected").cloned().unwrap_or(json!(true)),
                "requireProtected": body.get("requireProtected").cloned().unwrap_or(json!(false)),
                "universeQuota": 100, "universeQuotaSource": "deployment", "membershipPolicy": {},
            });
            let mut organization = organization;
            if let Some(quota) = body.get("universeQuota").filter(|quota| !quota.is_null()) {
                organization["universeQuota"] = quota.clone();
                organization["universeQuotaSource"] = json!("organization");
            }
            state.organizations.push(organization.clone());
            Some((200, json!({"organization": organization})))
        }
        ("PATCH", ["platform", "organizations", id]) => {
            let organization = state
                .organizations
                .iter_mut()
                .find(|candidate| candidate["id"] == *id)?;
            for (field, value) in body.as_object().unwrap() {
                organization[field] = value.clone();
            }
            Some((200, json!({"organization": organization})))
        }
        (
            "PUT",
            [
                "platform",
                "organizations",
                org,
                "apps",
                "by-handle",
                handle,
            ],
        ) => {
            let key = (org.to_string(), handle.to_string());
            let mut desired = body.clone();
            let dry_run = desired.as_object_mut()?.remove("dryRun") == Some(json!(true));
            let action = match state.apps.get(&key) {
                None => "create",
                Some(current) if current == &desired => "unchanged",
                Some(_) => "update",
            };
            if !dry_run {
                state.apps.insert(key, desired);
            }
            Some((
                200,
                json!({"action": action, "clientId": "app", "updated": [], "secretReplaced": false}),
            ))
        }
        ("GET", ["platform", "organizations", id, "service-users"]) => {
            let listed: Vec<&Value> = state
                .service_users
                .iter()
                .filter(|candidate| candidate["organizationId"] == *id)
                .collect();
            Some((200, json!({"serviceUsers": listed})))
        }
        ("POST", ["platform", "organizations", id, "service-users"]) if id.starts_with("org-") => {
            let service_user = json!({"id": format!("su-{}", body["name"].as_str().unwrap()), "organizationId": id, "name": body["name"], "role": body["role"], "enabled": true});
            state.service_users.push(service_user.clone());
            Some((200, json!({"serviceUser": service_user})))
        }
        ("PATCH", ["platform", "organizations", _, "service-users", id]) => {
            let service_user = state
                .service_users
                .iter_mut()
                .find(|candidate| candidate["id"] == *id)?;
            for (field, value) in body.as_object().unwrap() {
                service_user[field] = value.clone();
            }
            Some((200, json!({"serviceUser": service_user})))
        }
        ("POST", ["platform", "organizations", id, "universes"]) if id.starts_with("org-") => {
            let universe = json!({"lightspeedUniverseId": body["universeId"], "handle": body["handle"], "organizationId": id});
            state.universes.push(universe.clone());
            Some((200, json!({"universe": universe})))
        }
        ("GET", ["universes", reference])
            if reference.starts_with("declared-")
                || state
                    .universes
                    .iter()
                    .any(|universe| universe["lightspeedUniverseId"] == *reference) =>
        {
            match state.universes.iter().find(|universe| {
                universe["handle"] == *reference || universe["lightspeedUniverseId"] == *reference
            }) {
                Some(universe) => Some((
                    200,
                    json!({"universe": {"universeId": universe["lightspeedUniverseId"], "handle": universe["handle"], "protected": true}}),
                )),
                None => Some(not_found()),
            }
        }
        (
            "PUT",
            [
                "platform",
                "organizations",
                _,
                "service-users",
                _,
                "credentials",
            ],
        ) if body["name"] == "forbidden" => Some((
            403,
            json!({"type":"about:blank","title":"Forbidden","detail":"Declare service-user keys from a human session","status":403,"kind":"forbidden"}),
        )),
        (
            "PUT",
            [
                "platform",
                "organizations",
                _,
                "service-users",
                service_user,
                "credentials",
            ],
        ) => {
            let index = (
                (*service_user).to_owned(),
                body["name"].as_str().unwrap().to_owned(),
            );
            let current = state.keys.get(&index).cloned();
            let mut updated = Vec::new();
            if let Some(current) = &current {
                if current.get("restrictions") != body.get("restrictions") {
                    updated.push("restrictions");
                }
                if current.get("expiresAt") != body.get("expiresAt") {
                    updated.push("expiresAt");
                }
            }
            let outcome = json!({
                "credential": current.as_ref().map(|_| json!({"id": "declared-key"})),
                "created": current.is_none(),
                "secretReplaced": current.as_ref().is_some_and(|current| current["secret"] != body["secret"]),
                "updated": updated,
            });
            if body["dryRun"] != true {
                let mut stored = body.clone();
                stored.as_object_mut().unwrap().remove("dryRun");
                state.keys.insert(index, stored);
            }
            Some((200, outcome))
        }
        ("POST", ["platform", "credentials", key, "replace"]) => Some((
            200,
            json!({"credential": {"id": key}, "secret": "lsp_replaced"}),
        )),
        ("GET", ["vaults", reference]) => match state.vault(reference) {
            Some(vault) => Some((200, json!({ "vault": vault }))),
            None => Some(not_found()),
        },
        ("POST", ["vaults"]) => {
            let vault = json!({
                "vaultId": format!("00000000-0000-0000-0000-0000000000{:02x}", 0xb0 + state.vaults.len()),
                "handle": body["handle"], "displayName": body.get("displayName").cloned().unwrap_or(Value::Null),
                "metadata": {}, "universes": 0, "createdAtMs": 1, "updatedAtMs": 1,
            });
            state.vaults.push(vault.clone());
            Some((200, json!({ "vault": vault, "created": true })))
        }
        ("GET", ["vaults", id, "credentials"]) if state.vault(id).is_some() => Some((
            200,
            json!({ "credentials": state.vault_credentials.get(*id).cloned().unwrap_or_default() }),
        )),
        ("GET", ["vaults", id, "providers"]) if state.vault(id).is_some() => {
            Some((200, json!({ "providers": [] })))
        }
        ("PUT", ["vaults", id, "credentials", credential]) if state.vault(id).is_some() => {
            // The runtime refuses a brokered credential without an audience
            // in a shared vault.
            assert!(body["audience"].is_string(), "{body}");
            let mut view = credential_view(credential, id);
            view["audience"] = body["audience"].clone();
            view["hasSecret"] = json!(body.get("secret").is_some());
            let stored = state.vault_credentials.entry((*id).to_owned()).or_default();
            let created = !stored
                .iter()
                .any(|existing| existing["credentialId"] == *credential);
            if body["dryRun"] != true {
                stored.retain(|existing| existing["credentialId"] != *credential);
                stored.push(view.clone());
            }
            Some((
                200,
                json!({ "credential": view, "created": created, "secretReplaced": false }),
            ))
        }
        ("GET", ["platform", "vault-rules"]) => {
            let rules: Vec<&Value> = state.rules.values().flatten().collect();
            Some((200, json!({ "rules": rules })))
        }
        ("GET", ["platform", "vaults", reference, "rules"]) => {
            let Some(vault) = state.vault(reference) else {
                return Some(not_found());
            };
            let id = vault["vaultId"].as_str().unwrap().to_owned();
            Some((
                200,
                json!({ "vaultId": id, "rules": state.rules.get(&id).cloned().unwrap_or_default() }),
            ))
        }
        ("PUT", ["platform", "vaults", reference, "rules"]) => {
            let Some(vault) = state.vault(reference).cloned() else {
                return Some(not_found());
            };
            let id = vault["vaultId"].as_str().unwrap().to_owned();
            let mut views = Vec::new();
            for rule in body["rules"].as_array().unwrap() {
                let (organization_id, organization_handle) = match rule["organization"].as_str() {
                    None => (Value::Null, Value::Null),
                    Some(EXISTING_ORGANIZATION) => (json!(EXISTING_ORGANIZATION), json!("team-a")),
                    Some(name) => match state.organizations.iter().find(|organization| {
                        organization["id"] == name || organization["handle"] == name
                    }) {
                        Some(organization) => {
                            (organization["id"].clone(), organization["handle"].clone())
                        }
                        None => {
                            return Some((
                                400,
                                json!({"type":"about:blank","title":"Bad request","detail":format!("unknown organization {name}"),"status":400,"kind":"invalidRequest"}),
                            ));
                        }
                    },
                };
                views.push(json!({
                    "vaultId": id, "scope": rule["scope"], "organizationId": organization_id,
                    "organizationHandle": organization_handle, "mode": rule["mode"],
                    "position": rule.get("position").cloned().unwrap_or(json!(0)),
                }));
            }
            let mut rules = state.rules.clone();
            rules.insert(id.clone(), views.clone());
            let (before, after) = (
                state.existing_list(&state.rules),
                state.existing_list(&rules),
            );
            if vault["handle"] == IN_USE_VAULT && before.contains(&id) && !after.contains(&id) {
                return Some((
                    409,
                    json!({"type":"about:blank","title":"Conflict","detail":format!("existing-work still uses {IN_USE_VAULT}: mcpServers/tracker refers to it"),"status":409,"kind":"conflict"}),
                ));
            }
            let changes = if before == after {
                json!([])
            } else {
                json!([{ "universeId": EXISTING, "handle": "existing-work", "organizationId": EXISTING_ORGANIZATION, "before": before, "after": after }])
            };
            if body["dryRun"] != true {
                state.rules = rules;
            }
            Some((
                200,
                json!({ "vaultId": id, "rules": views, "changes": changes }),
            ))
        }
        ("GET", ["platform", "templates", reference]) => match state.template(reference) {
            Some(template) => Some((200, json!({ "template": template, "links": [] }))),
            None => Some(not_found()),
        },
        ("PUT", ["platform", "templates", reference]) => {
            // As the Platform: the files a template names are in the
            // template store before it is stored.
            if body["dryRun"] != true
                && let Some(missing) =
                    state.missing_snapshot(&["_template-store"], &body["content"])
            {
                return Some((
                    400,
                    json!({"type":"about:blank","title":"Bad request","detail":format!("{missing} is not in the template store"),"status":400,"kind":"invalidRequest"}),
                ));
            }
            let current = state.template(reference).cloned();
            let mut template = match (&current, body.get("content")) {
                (Some(current), _) => current.clone(),
                (None, Some(_)) => json!({
                    "id": format!("tpl-{reference}"), "handle": reference, "rules": [],
                    "linkCount": 0, "pendingCount": 0, "incompleteCount": 0,
                    "updatedBy": null, "updatedAt": "2026-12-09T00:00:00Z",
                }),
                (None, None) => {
                    return Some((
                        400,
                        json!({"type":"about:blank","title":"Bad request","detail":"content is required to create a template","status":400,"kind":"invalidRequest"}),
                    ));
                }
            };
            if let Some(content) = body.get("content") {
                assert!(
                    !content.to_string().contains("secretFrom"),
                    "a template never carries a secret: {content}"
                );
                template["content"] = content.clone();
                for field in ["displayName", "description"] {
                    template[field] = content.get(field).cloned().unwrap_or(Value::Null);
                }
                template["tags"] = content.get("tags").cloned().unwrap_or(json!([]));
                template["metadata"] = content.get("metadata").cloned().unwrap_or(json!({}));
                template["contentHash"] = json!(format!("{:x}", content.to_string().len()));
            }
            if let Some(rules) = body.get("rules") {
                let mut views = Vec::new();
                for rule in rules.as_array().unwrap() {
                    let (organization_id, organization_handle) = match rule["organization"].as_str()
                    {
                        None => (Value::Null, Value::Null),
                        Some(EXISTING_ORGANIZATION) => {
                            (json!(EXISTING_ORGANIZATION), json!("team-a"))
                        }
                        Some(name) => match state.organizations.iter().find(|organization| {
                            organization["id"] == name || organization["handle"] == name
                        }) {
                            Some(organization) => {
                                (organization["id"].clone(), organization["handle"].clone())
                            }
                            None => {
                                return Some((
                                    400,
                                    json!({"type":"about:blank","title":"Bad request","detail":format!("unknown organization {name}"),"status":400,"kind":"invalidRequest"}),
                                ));
                            }
                        },
                    };
                    views.push(json!({
                        "scope": rule["scope"], "organizationId": organization_id,
                        "organizationHandle": organization_handle, "mode": rule["mode"],
                        "takeOver": rule.get("takeOver").cloned().unwrap_or(json!(false)),
                        "starter": rule.get("starter").cloned().unwrap_or(json!(false)),
                    }));
                }
                template["rules"] = json!(views);
            }
            let before = current
                .as_ref()
                .is_some_and(|current| state.linked(current));
            let after = state.linked(&template);
            let link = match (before, after) {
                (false, true) => Some("added"),
                (true, false) => Some("removed"),
                (true, true) => Some("kept"),
                (false, false) => None,
            };
            let changes: Vec<Value> = link
                .map(|link| State::template_plan(&template, link))
                .into_iter()
                .collect();
            let dry_run = body["dryRun"] == true;
            if !dry_run {
                state
                    .templates
                    .retain(|stored| stored["id"] != template["id"]);
                state.templates.push(template.clone());
                state.claim(&template);
            }
            Some((
                200,
                json!({
                    "template": if dry_run && current.is_none() { Value::Null } else { template },
                    "created": current.is_none(), "changes": changes,
                    "truncated": false, "universeCount": changes.len(),
                }),
            ))
        }
        ("GET", ["platform", "universes", EXISTING, "templates"]) => {
            Some((200, state.existing_templates()))
        }
        // A universe a test creates got its required templates when it was
        // created, and they own every server they wrote.
        ("GET", ["platform", "universes", _, "templates"]) => {
            let resources: Vec<Value> = state
                .templates
                .iter()
                .filter(|template| State::template_mode(template) == Some("required"))
                .flat_map(|template| {
                    template["content"]["mcpServers"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|server| {
                            json!({
                                "kind": "mcpServer", "resourceId": server["serverId"], "path": "", "owner": "template",
                                "templateId": template["id"], "templateHandle": template["handle"],
                                "templateDisplayName": template["displayName"],
                            })
                        })
                })
                .collect();
            Some((200, json!({ "templates": [], "resources": resources })))
        }
        ("PUT", ["platform", "universes", EXISTING, "templates"]) => {
            let mut choices = Vec::new();
            let mut changes = Vec::new();
            for choice in body["templates"].as_array().unwrap() {
                let name = choice["template"].as_str().unwrap();
                let Some(template) = state
                    .template(name)
                    .filter(|template| State::template_mode(template) == Some("offered"))
                    .cloned()
                else {
                    return Some((
                        400,
                        json!({"type":"about:blank","title":"Bad request","detail":format!("{name} is not offered to existing-work"),"status":400,"kind":"invalidRequest"}),
                    ));
                };
                if !state.linked(&template) {
                    changes.push(State::template_plan(&template, "added"));
                }
                choices.push(json!({
                    "templateId": template["id"],
                    "takeOver": choice.get("takeOver").cloned().unwrap_or(json!(false)),
                }));
            }
            if body["dryRun"] != true {
                state.template_choices = choices;
                for template in state.templates.clone() {
                    state.claim(&template);
                }
            }
            let read = state.existing_templates();
            Some((
                200,
                json!({ "templates": read["templates"], "changes": changes }),
            ))
        }
        // Blobs and snapshots, as the runtime stores them: a blob under the
        // SHA-256 of its bytes, a snapshot under that of its manifest's
        // encoding, committed only when every blob it names is there.
        ("GET", ["universes", universe, "blobs", query]) if query.starts_with("presence?") => {
            let held = state.blobs.entry((*universe).to_owned()).or_default();
            let blobs: Vec<Value> = query["presence?".len()..]
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .map(|(_, value)| value.replace("%3A", ":"))
                .map(|blob| json!({ "blobRef": blob, "exists": held.contains(&blob) }))
                .collect();
            Some((200, json!({ "blobs": blobs })))
        }
        // The existing universe has no workspaces yet.
        ("GET", ["universes", EXISTING, "vfs", "workspaces", _]) => Some((
            404,
            json!({"type":"about:blank","title":"Not found","detail":"workspace not found","status":404,"kind":"notFound"}),
        )),
        ("POST", ["universes", universe, "blobs", "batch"]) => {
            use base64::Engine as _;
            let held = state.blobs.entry((*universe).to_owned()).or_default();
            let mut stored = Vec::new();
            for blob in body["blobs"].as_array()? {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(blob["bytesBase64"].as_str()?)
                    .ok()?;
                let reference = harness::BlobRef::from_bytes(&bytes).as_str().to_owned();
                held.insert(reference.clone());
                stored.push(json!({ "blobRef": reference, "bytes": bytes.len() }));
            }
            Some((200, json!({ "blobs": stored })))
        }
        ("POST", ["universes", universe, "vfs", "snapshots"]) => {
            let manifest: vfs::VfsSnapshotManifest =
                serde_json::from_value(body["manifest"].clone()).ok()?;
            let held = state.blobs.entry((*universe).to_owned()).or_default();
            if let Some(missing) = vfs::manifest_blob_refs(&manifest)
                .into_iter()
                .find(|blob| !held.contains(blob.as_str()))
            {
                return Some((
                    400,
                    json!({"type":"about:blank","title":"Bad request","detail":format!("missing blob {missing}"),"status":400,"kind":"invalidRequest"}),
                ));
            }
            let reference =
                harness::BlobRef::from_bytes(&vfs::encode_snapshot_manifest(&manifest).ok()?)
                    .as_str()
                    .to_owned();
            state
                .snapshots
                .entry((*universe).to_owned())
                .or_default()
                .insert(reference.clone());
            Some((
                200,
                json!({ "snapshotRef": reference, "files": manifest.totals.files, "bytes": manifest.totals.bytes }),
            ))
        }
        ("GET", ["platform", "universes", universe, "document"]) => {
            let document = state.documents.get(*universe).cloned();
            Some((200, json!({ "document": document, "link": null })))
        }
        ("PUT", ["platform", "universes", universe, "document"]) => {
            // As the Platform: the files a document names are in its universe.
            if body["dryRun"] != true
                && let Some(missing) =
                    state.missing_snapshot(&[universe, "existing-work"], &body["content"])
            {
                return Some((
                    400,
                    json!({"type":"about:blank","title":"Bad request","detail":format!("{missing} is not in the universe"),"status":400,"kind":"invalidRequest"}),
                ));
            }
            Some((200, state.put_document(universe, body)))
        }
        ("GET", ["vaults", EXISTING, "credentials"]) => {
            Some((200, json!({ "credentials": state.own_credential_views() })))
        }
        ("PUT", ["vaults", EXISTING, "credentials", credential]) => {
            let Some(stored) = state
                .own_credentials
                .iter_mut()
                .find(|stored| stored["view"]["credentialId"] == *credential)
            else {
                return Some((
                    200,
                    json!({ "credential": credential_view(credential, EXISTING), "created": false, "secretReplaced": body.get("secret").is_some() }),
                ));
            };
            let replaced = body.get("secret").is_some() && stored["secret"] != body["secret"];
            if body["dryRun"] != true {
                stored["secret"] = body["secret"].clone();
                stored["view"]["hasSecret"] = json!(true);
            }
            Some((
                200,
                json!({ "credential": stored["view"], "created": false, "secretReplaced": replaced }),
            ))
        }
        // An export reads every environment, closed ones included.
        ("GET", ["universes", EXISTING, environments])
            if environments.starts_with("environments?") =>
        {
            Some((200, json!({ "environments": [] })))
        }
        ("GET", ["platform", "universes", EXISTING, "vaults"]) => {
            Some((200, json!({ "vaults": state.existing_entries() })))
        }
        ("PUT", ["platform", "universes", EXISTING, "vaults"]) => {
            let mut chosen = Vec::new();
            for name in body["vaults"].as_array().unwrap() {
                let name = name.as_str().unwrap();
                let id = state
                    .vault(name)
                    .and_then(|vault| vault["vaultId"].as_str())
                    .map(str::to_owned);
                match id
                    .as_deref()
                    .and_then(|id| State::mode_under(&state.rules, id))
                {
                    Some("offered") => chosen.push(id.unwrap()),
                    _ => {
                        return Some((
                            400,
                            json!({"type":"about:blank","title":"Bad request","detail":format!("{name} is not offered to existing-work"),"status":400,"kind":"invalidRequest"}),
                        ));
                    }
                }
            }
            state.choices = chosen;
            Some((
                200,
                json!({ "vaults": state.existing_entries(), "changes": [] }),
            ))
        }
        ("PUT", ["universes", EXISTING, "mcp", "servers", _]) => {
            Some((200, json!({ "server": body["server"] })))
        }
        // A universe created by a test records nothing of its choice.
        ("PUT", ["platform", "universes", _, "vaults"]) => {
            Some((200, json!({ "vaults": [], "changes": [] })))
        }
        ("GET", ["platform", "universes", id]) => {
            let universe = state
                .universes
                .iter()
                .find(|universe| universe["lightspeedUniverseId"] == *id)?;
            Some((200, json!({"universe": universe})))
        }
        ("GET", ["platform", "universes", id, "access-policy"]) => Some((
            200,
            json!({"policy": state.policies.get(*id).cloned().unwrap_or(json!({}))}),
        )),
        ("PUT", ["platform", "universes", id, "access-policy"]) => {
            state
                .policies
                .insert((*id).to_owned(), body["policy"].clone());
            Some((200, json!({"policy": body["policy"]})))
        }
        ("GET", ["platform", "universes", id, "grants"]) => {
            let listed: Vec<&Value> = state
                .grants
                .iter()
                .filter(|grant| grant["universeId"] == *id)
                .collect();
            Some((200, json!({"grants": listed})))
        }
        // The existing universe chose incus; gpu is offered to it and pods
        // required. A choice of anything else is refused.
        ("GET", ["platform", "universes", _, "environment-providers"]) => Some((
            200,
            json!({"providers": provider_entries(&["incus"]), "sync": {"status":"synced","error":null}}),
        )),
        ("PUT", ["platform", "universes", id, "environment-providers"]) => {
            let chosen: Vec<&str> = body["providerIds"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            if chosen.iter().any(|id| !["incus", "gpu"].contains(id)) {
                return Some((
                    409,
                    json!({"type":"about:blank","title":"Conflict","detail":"not offered","status":409,"kind":"conflict"}),
                ));
            }
            let mut after: Vec<&str> = chosen.clone();
            after.push("pods");
            Some((
                200,
                json!({
                    "providers": provider_entries(&chosen),
                    "sync": {"status":"pending","error":null},
                    "changes": [{"universeId": id, "handle": "existing-work", "organizationId": EXISTING_ORGANIZATION, "before": ["incus", "pods"], "after": after, "affectedEnvironments": 2}],
                }),
            ))
        }
        // The runtime's providers, through the Platform's deployment proxy:
        // gpu is registered without a credential.
        ("GET", ["environment-providers", "gpu"]) => Some((
            200,
            json!({"provider": {"providerId":"gpu","displayName":"GPU","controllerEndpoint":"wss://gpu.example.com/controller","effectiveDataRouteBase":"wss://gpu.example.com/routes","hasCredential":false,"createdAtMs":1,"updatedAtMs":1}}),
        )),
        ("GET", ["environment-providers", _]) => Some(not_found()),
        ("PUT", ["environment-providers", id]) => {
            let mut provider = body.clone();
            provider["providerId"] = json!(id);
            provider.as_object_mut()?.remove("credential");
            Some((200, json!({"provider": provider})))
        }
        ("GET", ["platform", "environment-providers", id, "rules"]) => Some((
            200,
            json!({"providerId": id, "rules": [{"providerId": id, "scope":"deployment","organizationId":null,"organizationHandle":null,"mode":"offered"}]}),
        )),
        ("PUT", ["platform", "environment-providers", id, "rules"]) => Some((
            200,
            json!({
                "providerId": id,
                "rules": [],
                "changes": [{"universeId": EXISTING, "handle": "existing-work", "organizationId": EXISTING_ORGANIZATION, "before": [id], "after": [], "affectedEnvironments": 1}],
            }),
        )),
        ("PUT", ["platform", "universes", id, "grants"]) => {
            state.grants.retain(|grant| {
                !(grant["universeId"] == *id && grant["principal"] == body["principal"])
            });
            let grant = json!({"id": "grant", "universeId": id, "principal": body["principal"], "role": body["role"]});
            state.grants.push(grant.clone());
            Some((200, json!({"grant": grant})))
        }
        // Two pages of users: a request's cursor selects the second.
        ("GET", ["platform", users]) if users.starts_with("users?") || *users == "users" => {
            let (users, cursor) = if users.contains("cursor=page-2") {
                (json!([{"id":"user-b"}]), Value::Null)
            } else {
                (json!([{"id":"user-a"}]), json!("page-2"))
            };
            Some((200, json!({"users": users, "nextCursor": cursor})))
        }
        ("PUT", ["platform", "users"]) => Some((
            200,
            json!({"user": {"id":"user-a","externalId":body["externalId"],"revision":0}, "created": true}),
        )),
        ("POST", ["platform", "users", id, _]) => {
            Some((200, json!({"user": {"id": id, "revision": 1}})))
        }
        _ => None,
    }
}

struct Platform {
    endpoint: String,
    requests: Arc<Mutex<Vec<(String, String, Value)>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    directory: tempfile::TempDir,
    /// A workload token the CLI reads from a file, as a pipeline's is;
    /// otherwise the CLI sends a Platform API key.
    token_file: Option<std::path::PathBuf>,
}
impl Platform {
    fn start() -> Self {
        Self::with_platform_admin(false)
    }
    /// A person's key, discovered as a Platform that predates
    /// `deploymentActions` reports it.
    fn with_platform_admin(platform_admin: bool) -> Self {
        Self::with_discovery(json!({
            "principal": {"kind":"user","id":"creator","name":"Creator","platformAdmin":platform_admin},
            "credential": {"kind":"personalKey","id":"key-id"},
        }))
    }
    /// A deployment workload holding `actions`, authenticated by a workload
    /// token read from a file.
    fn deployment_workload(actions: &[&str]) -> Self {
        let mut platform = Self::with_discovery(json!({
            "principal": {"kind":"deploymentWorkload","id":"config-pipeline","name":"config-pipeline","platformAdmin":false,"deploymentActions":actions},
            "credential": {"kind":"federated","id":"config-pipeline"},
        }));
        let token = platform.directory.path().join("workload-token");
        std::fs::write(&token, "eyJ.workload.token").unwrap();
        platform.token_file = Some(token);
        platform
    }
    /// `details` holds the principal and credential Platform discovery
    /// reports.
    fn with_discovery(mut details: Value) -> Self {
        details["organizations"] = json!([]);
        details["restrictions"] = json!({});
        let listener = TcpListener::bind("127.0.0.1:0").expect("fixture bind");
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::spawn(move || {
            let mut state = State::default();
            while !stopping.load(Ordering::Relaxed) {
                let (mut socket, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 8192];
                let (method, path, body) = loop {
                    let count = socket.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|value| value == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]);
                        let size: usize = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length: ")
                                    .map(str::to_owned)
                            })
                            .unwrap_or_else(|| "0".into())
                            .parse()
                            .unwrap();
                        if bytes.len() >= end + 4 + size {
                            let mut request = headers.lines().next().unwrap().split_whitespace();
                            break (
                                request.next().unwrap().to_owned(),
                                request.next().unwrap().to_owned(),
                                if size == 0 {
                                    json!({})
                                } else {
                                    serde_json::from_slice(&bytes[end + 4..end + 4 + size]).unwrap()
                                },
                            );
                        }
                    }
                };
                recorded
                    .lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), body.clone()));
                let fixed = stateful(&mut state, &method, &path, &body);
                let (status, response) = if let Some(response) = fixed {
                    response
                } else {
                    match (method.as_str(), path.as_str()) {
                        (_, "/api/v1/connection") => (
                            200,
                            json!({"runtime":"platform","contractRevision":"1","caller":{"single":false},"serverInfo":{"name":"Platform","version":"test"},"platform":details}),
                        ),
                        ("GET", "/api/v1/platform/organizations/organization-a") => {
                            (200, json!({"organization":{"id":"organization-a"}}))
                        }
                        ("PUT", "/api/v1/platform/organizations/organization-a/members/user-b") => {
                            (
                                200,
                                json!({"member":{"userId":"user-b","role":body["role"]}}),
                            )
                        }
                        ("POST", "/api/v1/platform/organizations/organization-a/service-users") => {
                            (
                                200,
                                json!({"serviceUser":{"id":"worker","name":body["name"],"role":body["role"]}}),
                            )
                        }
                        ("POST", "/api/v1/platform/organizations/organization-a/universes") => (
                            200,
                            json!({"universe":{"lightspeedUniverseId":body["universeId"],"handle":body["handle"],"organizationId":"organization-a"}}),
                        ),
                        ("GET", "/api/v1/universes/new-work") => (
                            404,
                            json!({"type":"about:blank","title":"Not found","detail":"not found","status":404,"kind":"notFound"}),
                        ),
                        (
                            "GET",
                            "/api/v1/universes/existing-work"
                            | "/api/v1/universes/00000000-0000-0000-0000-000000000002",
                        ) => (
                            200,
                            json!({"universe":{"universeId":"00000000-0000-0000-0000-000000000002","handle":"existing-work","protected":false}}),
                        ),
                        // The providers the universe is bound to, as the
                        // runtime reports them.
                        (
                            "GET",
                            "/api/v1/universes/00000000-0000-0000-0000-000000000002/environment-providers",
                        ) => (
                            200,
                            json!({"providers":[{"providerId":"incus"},{"providerId":"pods"}]}),
                        ),
                        (
                            "PUT",
                            "/api/v1/universes/00000000-0000-0000-0000-000000000002/configuration",
                        ) => (200, json!({"universe":body})),
                        // An MCP server whose header uses a credential of a
                        // shared vault, as a direct connection stored it.
                        (
                            "GET",
                            "/api/v1/universes/00000000-0000-0000-0000-000000000002/mcp/servers",
                        ) => (200, json!({"servers":[tracker_server()]})),
                        // The universe's vaults, its own first, with what
                        // each holds: the shared vault has the credential.
                        (
                            "GET",
                            "/api/v1/universes/00000000-0000-0000-0000-000000000002/vaults",
                        ) => (
                            200,
                            json!({"vaults":[
                                {"vaultId":EXISTING,"position":0,"own":true,"credentials":[credential_view("own-token", EXISTING)],"providers":[]},
                                {"vaultId":SHARED_VAULT,"position":1,"own":false,"credentials":[credential_view("tracker-token", SHARED_VAULT)],"providers":[]},
                            ]}),
                        ),
                        (
                            "GET",
                            "/api/v1/vaults/00000000-0000-0000-0000-000000000002/credentials",
                        ) => (
                            200,
                            json!({"credentials":[credential_view("own-token", EXISTING)]}),
                        ),
                        (
                            "GET",
                            "/api/v1/vaults/00000000-0000-0000-0000-000000000002/providers",
                        ) => (200, json!({"providers":[]})),
                        (
                            "GET",
                            "/api/v1/platform/universes/00000000-0000-0000-0000-000000000002",
                        ) => (
                            200,
                            json!({"universe":{"lightspeedUniverseId":EXISTING,"handle":"existing-work","organizationId":EXISTING_ORGANIZATION}}),
                        ),
                        (
                            "GET",
                            "/api/v1/universes/00000000-0000-0000-0000-000000000002/model-defaults",
                        ) => (200, json!({"defaults":{}})),
                        (
                            "GET",
                            "/api/v1/universes/00000000-0000-0000-0000-000000000002/environment-registration-keys",
                        ) => (200, json!({"registrationKeys":[]})),
                        (
                            "GET",
                            "/api/v1/universes/00000000-0000-0000-0000-000000000002/profiles",
                        ) => (200, json!({"profiles":[]})),
                        (
                            "GET",
                            "/api/v1/universes/00000000-0000-0000-0000-000000000002/vfs/workspaces",
                        ) => (200, json!({"workspaces":[]})),
                        ("POST", "/api/v1/platform/credentials") => (
                            200,
                            json!({"credential":{"id":"key-id"},"secret":"lsk_supersecret"}),
                        ),
                        _ => (
                            500,
                            json!({"type":"about:blank","title":"Unexpected request","detail":format!("{method} {path}"),"status":500,"kind":"internal"}),
                        ),
                    }
                };
                let response = response.to_string();
                write!(socket, "HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });
        Self {
            endpoint,
            requests,
            stop,
            worker: Some(worker),
            directory: tempfile::tempdir().unwrap(),
            token_file: None,
        }
    }
    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lightspeed"));
        command
            .current_dir(self.directory.path())
            .args(args)
            .env(
                "LIGHTSPEED_CONFIG_DIR",
                self.directory.path().join("config"),
            )
            .env("LIGHTSPEED_API_URL", &self.endpoint)
            .env_remove("LIGHTSPEED_UNIVERSE");
        match &self.token_file {
            Some(token_file) => command
                .env("LIGHTSPEED_API_TOKEN_FILE", token_file)
                .env_remove("LIGHTSPEED_API_TOKEN"),
            None => command
                .env("LIGHTSPEED_API_TOKEN", "lsk_fixture")
                .env_remove("LIGHTSPEED_API_TOKEN_FILE"),
        };
        command.output().unwrap()
    }
    fn success(&self, args: &[&str]) -> String {
        let result = self.run(args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    }
}
impl Drop for Platform {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.expect("HTTP fixture worker failed");
        }
    }
}

#[test]
fn organization_members_use_native_routes_and_path_owned_identifiers() {
    let platform = Platform::start();
    platform.success(&[
        "--organization",
        "organization-a",
        "platform",
        "organization",
        "member",
        "set-role",
        "user-b",
        "--role",
        "creator",
    ]);
    let requests = platform.requests.lock().unwrap();
    let request = requests
        .iter()
        .find(|(method, _, _)| method == "PUT")
        .unwrap();
    assert_eq!(
        request.1,
        "/api/v1/platform/organizations/organization-a/members/user-b"
    );
    assert_eq!(request.2, json!({"role":"creator"}));
}
#[test]
fn a_deployment_workload_provisions_lists_and_suspends_users_without_an_organization() {
    let platform = Platform::deployment_workload(&["provisionCompanyUsers"]);
    platform.success(&[
        "platform",
        "user",
        "put",
        "--external-id",
        "directory/42",
        "--name",
        "Ada",
        "--email",
        "ada@example.com",
        "--issuer",
        "https://id.example.com",
        "--subject",
        "s-42",
    ]);
    let listed: Value = serde_json::from_str(&platform.success(&[
        "platform", "user", "list", "--all", "--status", "active", "--limit", "1",
    ]))
    .unwrap();
    assert_eq!(
        listed,
        json!({"users":[{"id":"user-a"},{"id":"user-b"}],"nextCursor":null})
    );
    platform.success(&[
        "platform",
        "user",
        "suspend",
        "user/a",
        "--reason",
        "Left the company",
        "--expected-revision",
        "0",
    ]);
    let requests = platform.requests.lock().unwrap();
    let sent: Vec<_> = requests
        .iter()
        .filter(|(_, path, _)| path.starts_with("/api/v1/platform/users"))
        .map(|(method, path, body)| (method.as_str(), path.as_str(), body.clone()))
        .collect();
    assert_eq!(
        sent,
        vec![
            (
                "PUT",
                "/api/v1/platform/users",
                json!({"externalId":"directory/42","name":"Ada","email":"ada@example.com",
                       "identity":{"issuer":"https://id.example.com","subject":"s-42"}}),
            ),
            (
                "GET",
                "/api/v1/platform/users?limit=1&status=active",
                json!({})
            ),
            (
                "GET",
                "/api/v1/platform/users?cursor=page-2&limit=1&status=active",
                json!({})
            ),
            (
                "POST",
                "/api/v1/platform/users/user%2Fa/suspend",
                json!({"reason":"Left the company","expectedRevision":0}),
            ),
        ]
    );
}
#[test]
fn service_user_creation_uses_the_selected_organization() {
    let platform = Platform::start();
    platform.success(&[
        "--organization",
        "organization-a",
        "platform",
        "service-user",
        "create",
        "Automation",
        "--role",
        "creator",
    ]);
    let requests = platform.requests.lock().unwrap();
    let request = requests
        .iter()
        .find(|(method, _, _)| method == "POST")
        .unwrap();
    assert_eq!(
        request.1,
        "/api/v1/platform/organizations/organization-a/service-users"
    );
    assert_eq!(request.2, json!({"name":"Automation","role":"creator"}));
}
#[test]
fn platform_creation_uses_selected_organization_and_explicit_owner() {
    let platform = Platform::start();
    platform.success(&[
        "--organization",
        "organization-a",
        "universe",
        "create",
        "--handle",
        "new-work",
        "--name",
        "Work",
        "--owner-user",
        "creator",
        "--metadata",
        "team=blue",
    ]);
    let requests = platform.requests.lock().unwrap();
    let request = requests
        .iter()
        .find(|(method, _, _)| method == "POST")
        .unwrap();
    assert_eq!(
        request.1,
        "/api/v1/platform/organizations/organization-a/universes"
    );
    assert_eq!(
        request.2["initialOwner"],
        json!({"kind":"user","id":"creator"})
    );
    assert_eq!(request.2["metadata"], json!({"team":"blue"}));
    assert!(
        request.2.get("protected").is_none(),
        "organization default remains authoritative"
    );
}
#[test]
fn configuration_provisions_through_platform_with_default_protection() {
    let platform = Platform::start();
    let path = platform.directory.path().join("universe.json");
    std::fs::write(
        &path,
        r#"{"schemaVersion":1,"kind":"universe","handle":"new-work"}"#,
    )
    .unwrap();
    platform.success(&[
        "--organization",
        "organization-a",
        "config",
        "apply",
        "--file",
        path.to_str().unwrap(),
    ]);
    let requests = platform.requests.lock().unwrap();
    let request = requests
        .iter()
        .find(|(method, _, _)| method == "POST")
        .unwrap();
    assert_eq!(
        request.1,
        "/api/v1/platform/organizations/organization-a/universes"
    );
    assert_eq!(request.2["protected"], true);
}
#[test]
fn api_key_secret_requires_explicit_destination_and_is_excluded_from_regular_output() {
    let platform = Platform::start();
    assert!(
        !platform
            .run(&["platform", "api-key", "create", "Automation"])
            .status
            .success()
    );
    assert!(
        !platform
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(method, _, _)| method == "POST")
    );
    let path = platform.directory.path().join("secret");
    let output = platform.success(&[
        "platform",
        "api-key",
        "create",
        "Automation",
        "--read-only",
        "--output-secret",
        path.to_str().unwrap(),
    ]);
    assert!(!output.contains("lsk_supersecret"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "lsk_supersecret\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn configuration_retry_keeps_an_explicit_provisioning_uuid() {
    let platform = Platform::start();
    let path = platform.directory.path().join("retry.json");
    std::fs::write(
        &path,
        r#"{"schemaVersion":1,"kind":"universe","handle":"new-work"}"#,
    )
    .unwrap();
    let id = "22222222-2222-4222-8222-222222222222";
    let args = [
        "--organization",
        "organization-a",
        "config",
        "apply",
        "--file",
        path.to_str().unwrap(),
        "--universe-id",
        id,
    ];
    platform.success(&args);
    platform.success(&args);
    let requests = platform.requests.lock().unwrap();
    let creations: Vec<_> = requests
        .iter()
        .filter(|(method, _, _)| method == "POST")
        .collect();
    assert_eq!(creations.len(), 2);
    assert!(
        creations
            .iter()
            .all(|(_, _, body)| body["universeId"] == id)
    );
}

/// The writes a run sent, by method and path.
fn writes(platform: &Platform) -> Vec<(String, String, Value)> {
    platform
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, body)| method != "GET" && body["dryRun"] != true)
        .cloned()
        .collect()
}

#[test]
fn a_universe_owner_chooses_offered_providers_through_platform() {
    let platform = Platform::start();
    std::fs::write(
        platform.directory.path().join("universe.json"),
        json!({"schemaVersion":1,"kind":"universe","handle":"existing-work","environmentProviders":[{"providerId":"gpu"},{"providerId":"pods"}]}).to_string(),
    )
    .unwrap();
    let diff = platform.run(&["config", "diff", "--json", "-f", "universe.json"]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let steps: Value = serde_json::from_slice(&diff.stdout).unwrap();
    let steps: Vec<&Value> = steps
        .as_array()
        .unwrap()
        .iter()
        .filter(|step| step["section"] == "environmentProviders")
        .collect();
    assert_eq!(steps.len(), 2, "{steps:?}");
    // pods is required: attached anyway, and never sent as a choice.
    assert_eq!(steps[0]["action"], "skipped", "{steps:?}");
    assert!(
        steps[0]["message"]
            .as_str()
            .unwrap()
            .contains("pods is required")
    );
    assert_eq!(steps[1]["action"], "update", "{steps:?}");
    assert_eq!(
        steps[1]["message"],
        "chooses gpu; stops using incus (2 environments affected)"
    );
    assert!(writes(&platform).is_empty());

    platform.success(&["config", "apply", "-f", "universe.json"]);
    let writes = writes(&platform);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        writes[0].1,
        format!("/api/v1/platform/universes/{EXISTING}/environment-providers")
    );
    assert_eq!(writes[0].2, json!({"providerIds":["gpu"]}));
    // Binding writes go through the Platform's choices, never the runtime.
    assert!(
        platform
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(_, path, _)| !path.contains("deployment-provider-bindings"))
    );
}

#[test]
fn a_provider_not_offered_to_the_universe_is_a_conflict_not_a_dropped_choice() {
    let platform = Platform::start();
    std::fs::write(
        platform.directory.path().join("universe.json"),
        json!({"schemaVersion":1,"kind":"universe","handle":"existing-work","environmentProviders":[{"providerId":"incus"},{"providerId":"gpuu"}]}).to_string(),
    )
    .unwrap();
    let result = platform.run(&["config", "apply", "-f", "universe.json"]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(
        report.contains("gpuu is not offered to existing-work"),
        "{report}"
    );
    assert!(writes(&platform).is_empty());
}

#[test]
fn unchanged_or_unmanaged_provider_choices_write_nothing() {
    for choices in [None, Some(json!([{"providerId":"incus"}]))] {
        let platform = Platform::start();
        let mut document = json!({"schemaVersion":1,"kind":"universe","handle":"existing-work"});
        if let Some(choices) = choices {
            document["environmentProviders"] = choices;
        }
        std::fs::write(
            platform.directory.path().join("universe.json"),
            document.to_string(),
        )
        .unwrap();
        platform.success(&["config", "apply", "-f", "universe.json"]);
        assert!(
            platform
                .requests
                .lock()
                .unwrap()
                .iter()
                .all(|(method, _, _)| method == "GET")
        );
    }
}

#[test]
fn a_created_universe_puts_its_choices_once_it_exists() {
    let platform = Platform::start();
    std::fs::write(
        platform.directory.path().join("universe.json"),
        json!({"schemaVersion":1,"kind":"universe","handle":"new-work","environmentProviders":[{"providerId":"gpu"}]}).to_string(),
    )
    .unwrap();
    platform.success(&[
        "--organization",
        "organization-a",
        "config",
        "apply",
        "-f",
        "universe.json",
    ]);
    let writes = writes(&platform);
    let creation = writes
        .iter()
        .position(|(method, _, _)| method == "POST")
        .expect("the universe is created");
    let (_, path, body) = writes
        .iter()
        .skip(creation)
        .find(|(_, path, _)| path.ends_with("/environment-providers"))
        .expect("the choices are put");
    let id = writes[creation].2["universeId"].as_str().unwrap();
    assert_eq!(
        path,
        &format!("/api/v1/platform/universes/{id}/environment-providers")
    );
    assert_eq!(body, &json!({"providerIds":["gpu"]}));
}

fn provider_document(platform: &Platform, document: Value) {
    std::fs::write(
        platform.directory.path().join("provider.json"),
        document.to_string(),
    )
    .unwrap();
}

#[test]
fn an_environment_provider_document_needs_configure_deployment() {
    let platform = Platform::start();
    provider_document(
        &platform,
        json!({"schemaVersion":1,"kind":"environmentProvider","providerId":"gpu","appliesTo":[]}),
    );
    let result = platform.run(&["config", "apply", "-f", "provider.json"]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(report.contains("managed by a Platform Admin"), "{report}");
    assert!(writes(&platform).is_empty());

    let workload = Platform::deployment_workload(&["manageVaults"]);
    provider_document(
        &workload,
        json!({"schemaVersion":1,"kind":"environmentProvider","providerId":"gpu","appliesTo":[]}),
    );
    let result = workload.run(&["config", "apply", "-f", "provider.json"]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(report.contains("environment provider"), "{report}");
    assert!(writes(&workload).is_empty());
}

#[test]
fn an_environment_provider_document_registers_the_provider_and_puts_its_rules() {
    let platform = Platform::with_platform_admin(true);
    std::fs::write(
        platform.directory.path().join("gpu-token"),
        "provider-secret\n",
    )
    .unwrap();
    provider_document(
        &platform,
        json!({
            "schemaVersion": 1, "kind": "environmentProvider", "providerId": "gpu",
            "controllerEndpoint": "wss://gpu.example.com/v2/controller",
            "credentialFrom": {"file": "gpu-token"},
            "appliesTo": [{"scope":"personalOrganizations","mode":"required"}],
        }),
    );
    let diff = platform.run(&["config", "diff", "--json", "-f", "provider.json"]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let steps: Value = serde_json::from_slice(&diff.stdout).unwrap();
    let steps = steps.as_array().unwrap();
    assert_eq!(steps[0]["section"], "environmentProvider", "{steps:?}");
    assert_eq!(steps[0]["action"], "update", "{steps:?}");
    assert_eq!(steps[1]["section"], "appliesTo", "{steps:?}");
    assert_eq!(steps[1]["action"], "update", "{steps:?}");
    assert_eq!(
        steps[1]["message"],
        "detaches from existing-work (1 environment affected)"
    );
    assert!(!String::from_utf8_lossy(&diff.stdout).contains("provider-secret"));
    assert!(writes(&platform).is_empty());

    platform.success(&["config", "apply", "-f", "provider.json"]);
    let writes = writes(&platform);
    assert_eq!(writes.len(), 2, "{writes:?}");
    // The registration keeps what the document leaves out, and sends the
    // credential the stored provider lacks.
    assert_eq!(writes[0].1, "/api/v1/environment-providers/gpu");
    assert_eq!(
        writes[0].2,
        json!({"displayName":"GPU","controllerEndpoint":"wss://gpu.example.com/v2/controller","credential":"provider-secret"})
    );
    assert_eq!(
        writes[1].1,
        "/api/v1/platform/environment-providers/gpu/rules"
    );
    assert_eq!(
        writes[1].2,
        json!({"rules":[{"scope":"personalOrganizations","mode":"required"}]})
    );
}

#[test]
fn distributing_an_existing_provider_does_not_rewrite_registration_or_credentials() {
    let platform = Platform::with_platform_admin(true);
    let rules = json!([{"scope":"deployment","mode":"required"}]);
    provider_document(
        &platform,
        json!({
            "schemaVersion": 1, "kind": "environmentProvider", "providerId": "gpu", "appliesTo": rules,
        }),
    );
    platform.success(&["config", "apply", "-f", "provider.json"]);
    let writes = writes(&platform);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        writes[0].1,
        "/api/v1/platform/environment-providers/gpu/rules"
    );
    assert_eq!(writes[0].2, json!({"rules": rules}));
}

#[test]
fn a_provider_document_that_matches_writes_nothing() {
    let platform = Platform::with_platform_admin(true);
    provider_document(
        &platform,
        json!({
            "schemaVersion": 1, "kind": "environmentProvider", "providerId": "gpu",
            "displayName": "GPU", "controllerEndpoint": "wss://gpu.example.com/controller",
            "appliesTo": [{"scope":"deployment","mode":"offered"}],
        }),
    );
    let output = platform.success(&["config", "diff", "--json", "-f", "provider.json"]);
    let steps: Value = serde_json::from_str(&output).unwrap();
    assert!(
        steps
            .as_array()
            .unwrap()
            .iter()
            .all(|step| step["action"] == "unchanged"),
        "{steps}"
    );
    assert!(writes(&platform).is_empty());
}

#[test]
fn an_unregistered_provider_needs_its_controller_endpoint() {
    let platform = Platform::with_platform_admin(true);
    provider_document(
        &platform,
        json!({"schemaVersion":1,"kind":"environmentProvider","providerId":"new-pods","displayName":"Pods"}),
    );
    let result = platform.run(&["config", "apply", "-f", "provider.json"]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(report.contains("give its controllerEndpoint"), "{report}");

    provider_document(
        &platform,
        json!({"schemaVersion":1,"kind":"environmentProvider","providerId":"new-pods","controllerEndpoint":"unix:///run/pods.sock","dataRouteBase":"ws://127.0.0.1:9000/routes"}),
    );
    platform.success(&["config", "apply", "-f", "provider.json"]);
    let writes = writes(&platform);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0].1, "/api/v1/environment-providers/new-pods");
    assert_eq!(
        writes[0].2,
        json!({"controllerEndpoint":"unix:///run/pods.sock","dataRouteBase":"ws://127.0.0.1:9000/routes"})
    );
}

#[test]
fn export_writes_an_environment_provider_document_and_a_universes_choices() {
    let platform = Platform::with_platform_admin(true);
    let output = platform.success(&[
        "config",
        "export",
        "--kind",
        "environment-provider",
        "--provider",
        "gpu",
        "--format",
        "json",
    ]);
    let document: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(
        document,
        json!({
            "schemaVersion": 1, "kind": "environmentProvider", "providerId": "gpu",
            "displayName": "GPU", "controllerEndpoint": "wss://gpu.example.com/controller",
            "appliesTo": [{"scope":"deployment","mode":"offered"}],
        })
    );
    // A universe declares the offered providers it chose, not the required
    // ones it is bound to.
    let read = platform.success(&["--universe", "existing-work", "config", "export"]);
    let exported: Value = serde_yaml::from_str(&read).unwrap();
    assert_eq!(
        exported["environmentProviders"],
        json!([{"providerId":"incus"}]),
        "{read}"
    );
}

#[test]
fn a_reference_to_a_shared_vault_is_resolved_through_the_universes_attached_vaults() {
    let platform = Platform::start();
    let document = |vault: Option<&str>| {
        let mut header = json!({"type":"credential","credentialId":"tracker-token"});
        if let Some(vault) = vault {
            header["vault"] = json!(vault);
        }
        json!({
            "schemaVersion": 1, "kind": "universe", "handle": "existing-work",
            "mcpServers": [{
                "serverId": "tracker", "serverUrl": "https://tracker.example.com/mcp",
                "defaultServerLabel": "tracker", "headers": {"x-api-key": header},
            }],
        })
    };
    // As an export through Platform names it, by UUID, and with the vault
    // left out: either way the plan names the vault. The universe document
    // takes the server over, as the Platform's dry run reports.
    for vault in [Some(SHARED_VAULT), None] {
        std::fs::write(
            platform.directory.path().join("universe.json"),
            document(vault).to_string(),
        )
        .unwrap();
        let diff = platform.run(&["config", "diff", "--json", "-f", "universe.json"]);
        assert_eq!(
            diff.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&diff.stderr)
        );
        let steps: Value = serde_json::from_slice(&diff.stdout).unwrap();
        let server = steps
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["section"] == "mcpServers")
            .unwrap();
        assert_eq!(server["action"], "update", "{steps}");
        assert_eq!(
            server["message"],
            format!(
                "the document takes over the universe's own resource; credentials/tracker-token from vault {SHARED_VAULT}"
            ),
            "{steps}"
        );
    }
    // Only the universe-addressed list is used, never a shared vault's own
    // methods or the universe's vault list, and nothing is written.
    let requests = platform.requests.lock().unwrap().clone();
    assert!(
        requests
            .iter()
            .all(|(method, _, body)| method == "GET" || body["dryRun"] == true),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|(_, path, _)| path.ends_with(&format!("/universes/{EXISTING}/vaults"))),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .all(|(_, path, _)| !path.contains(&format!("/vaults/{SHARED_VAULT}"))),
        "{requests:?}"
    );

    // A vault named by handle cannot be resolved through Platform.
    std::fs::write(
        platform.directory.path().join("universe.json"),
        document(Some("research-shared")).to_string(),
    )
    .unwrap();
    let refused = platform.run(&["config", "diff", "-f", "universe.json"]);
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(
        message.contains("in vault research-shared")
            && message.contains("direct runtime connection"),
        "{message}"
    );
}

#[test]
fn creator_configuration_is_applied_by_creation_without_a_second_lifecycle_write() {
    let platform = Platform::start();
    std::fs::write(
        platform.directory.path().join("universe.json"),
        json!({"schemaVersion":1,"kind":"universe","handle":"new-work","displayName":"New work","protected":false,"metadata":{"purpose":"automation"}}).to_string(),
    ).unwrap();
    platform.success(&[
        "--organization",
        "organization-a",
        "config",
        "apply",
        "-f",
        "universe.json",
    ]);
    let requests = platform.requests.lock().unwrap();
    let writes: Vec<_> = requests
        .iter()
        .filter(|(method, _, _)| method != "GET")
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].0, "POST");
    assert_eq!(
        writes[0].1,
        "/api/v1/platform/organizations/organization-a/universes"
    );
    assert_eq!(writes[0].2["name"], "New work");
    assert_eq!(writes[0].2["protected"], false);
    assert_eq!(writes[0].2["metadata"], json!({"purpose":"automation"}));
}

#[test]
fn owner_configuration_updates_do_not_resubmit_unchanged_protection() {
    let platform = Platform::start();
    std::fs::write(
        platform.directory.path().join("universe.json"),
        json!({"schemaVersion":1,"kind":"universe","handle":"existing-work","protected":false,"metadata":{"purpose":"automation"}}).to_string(),
    ).unwrap();
    platform.success(&["config", "apply", "-f", "universe.json"]);
    let requests = platform.requests.lock().unwrap();
    let writes: Vec<_> = requests
        .iter()
        .filter(|(method, _, _)| method != "GET")
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].1,
        "/api/v1/universes/00000000-0000-0000-0000-000000000002/configuration"
    );
    assert_eq!(writes[0].2, json!({"metadata":{"purpose":"automation"}}));
}

fn write_documents(platform: &Platform, files: &[(&str, &str)]) -> String {
    let directory = platform.directory.path().join("documents");
    std::fs::create_dir_all(&directory).unwrap();
    for (name, text) in files {
        std::fs::write(directory.join(name), text).unwrap();
    }
    directory.to_string_lossy().into_owned()
}

const ORGANIZATION_DOCUMENT: &str = "schemaVersion: 1
kind: organization
handle: research
displayName: Research
baseUniverseRole: null
universeQuota: 20
membershipPolicy:
  members:
    - { externalId: Employee-1, role: member }
    - { userId: user-2, role: creator }
  directoryGroupMappings:
    - { issuer: \"https://id.example\", group: research, role: member }
serviceUsers:
  - { name: deployer, role: creator }
";

#[test]
fn documents_declare_an_organization_and_a_universe_with_its_access_in_one_run() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[
            ("research.yaml", ORGANIZATION_DOCUMENT),
            (
                "work.yaml",
                "schemaVersion: 1
kind: universe
handle: declared-work
organization: research
access:
  members:
    - { externalId: Employee-1, role: operator }
    - { userId: user-2, role: contributor }
  directoryGroupMappings:
    - { issuer: \"https://id.example\", group: research-ops, role: operator }
  serviceUsers:
    - { name: deployer, role: owner }
",
            ),
        ],
    );
    platform.success(&["config", "apply", "-f", &documents]);
    let writes: Vec<(String, String, Value)> = platform
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, _)| method != "GET")
        .cloned()
        .collect();
    let paths: Vec<(&str, &str)> = writes
        .iter()
        .map(|(method, path, _)| (method.as_str(), path.as_str()))
        .collect();
    // The organization and its service user come first, so the universe and
    // its grant find them.
    assert_eq!(
        paths,
        [
            ("POST", "/api/v1/platform/organizations"),
            ("PATCH", "/api/v1/platform/organizations/org-research"),
            (
                "POST",
                "/api/v1/platform/organizations/org-research/service-users"
            ),
            (
                "POST",
                "/api/v1/platform/organizations/org-research/universes"
            ),
            (
                "PUT",
                &*format!(
                    "/api/v1/platform/universes/{}/access-policy",
                    writes[3].2["universeId"].as_str().unwrap()
                )
            ),
            (
                "PUT",
                &*format!(
                    "/api/v1/platform/universes/{}/grants",
                    writes[3].2["universeId"].as_str().unwrap()
                )
            ),
        ]
    );
    assert_eq!(
        writes[0].2,
        json!({"name": "Research", "handle": "research", "baseUniverseRole": null, "universeQuota": 20})
    );
    assert_eq!(
        writes[1].2["membershipPolicy"]["directoryGroupMappings"][0]["group"],
        "research"
    );
    assert_eq!(writes[2].2, json!({"name": "deployer", "role": "creator"}));
    assert_eq!(
        writes[1].2["membershipPolicy"]["members"],
        json!([
            {"externalId":"Employee-1","role":"member"}, {"userId":"user-2","role":"creator"}
        ])
    );
    assert_eq!(
        writes[4].2["policy"]["members"],
        json!([
            {"externalId":"Employee-1","role":"operator"}, {"userId":"user-2","role":"contributor"}
        ])
    );
    assert_eq!(
        writes[5].2,
        json!({"principal": {"kind": "serviceUser", "id": "su-deployer"}, "role": "owner"})
    );
    drop(writes);
    // Applied, the documents describe what is there.
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert!(
        diff.status.success(),
        "{}{}",
        String::from_utf8_lossy(&diff.stdout),
        String::from_utf8_lossy(&diff.stderr)
    );
}

#[test]
fn a_grant_to_an_undeclared_service_user_is_refused_before_anything_is_written() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[
            ("research.yaml", ORGANIZATION_DOCUMENT),
            (
                "work.yaml",
                "schemaVersion: 1
kind: universe
handle: declared-work
organization: research
access:
  serviceUsers:
    - { name: ghost, role: viewer }
",
            ),
        ],
    );
    let result = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("no service user named ghost"));
    assert!(
        platform
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(method, _, _)| method == "GET")
    );
}

#[test]
fn only_a_platform_admin_sets_an_organization_universe_limit() {
    let platform = Platform::start();
    let documents = write_documents(&platform, &[("research.yaml", ORGANIZATION_DOCUMENT)]);
    let result = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stdout)
            .contains("only a Platform Admin sets a universe limit")
    );
    assert!(
        platform
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(method, _, _)| method == "GET")
    );
}

#[test]
fn an_exported_organization_applies_without_changes() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(&platform, &[("research.yaml", ORGANIZATION_DOCUMENT)]);
    platform.success(&["config", "apply", "-f", &documents]);
    let exported = platform.success(&[
        "--organization",
        "org-research",
        "config",
        "export",
        "--kind",
        "organization",
    ]);
    let document: Value = serde_yaml::from_str(&exported).unwrap();
    assert_eq!(document["kind"], "organization");
    assert_eq!(document["handle"], "research");
    assert_eq!(document["displayName"], "Research");
    assert!(document.get("name").is_none());
    assert_eq!(document["universeQuota"], 20);
    assert_eq!(
        document["serviceUsers"],
        json!([{"name": "deployer", "role": "creator"}])
    );
    let reexported = write_documents(&platform, &[("research.yaml", &exported)]);
    let diff = platform.run(&["config", "diff", "-f", &reexported]);
    assert!(
        diff.status.success(),
        "{}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

#[test]
fn an_organization_app_resolves_its_secret_and_reapplies_without_a_write() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[(
            "guide.yaml",
            "schemaVersion: 1
kind: organization
handle: research
displayName: Research
apps:
  - handle: user-guide
    name: User Guide
    redirectUris: [https://guide.example/callback]
    universes: { kind: organization }
    secretFrom: { file: ./app.key }
",
        )],
    );
    let secret = format!("lsc_{}", "a".repeat(48));
    std::fs::write(std::path::Path::new(&documents).join("app.key"), &secret).unwrap();
    let diff = ["config", "diff", "-f", &documents];
    assert_eq!(platform.run(&diff).status.code(), Some(2));
    let args = ["config", "apply", "-f", &documents];
    assert!(!platform.success(&args).contains(&secret));
    assert!(platform.run(&diff).status.success());
    assert!(!platform.success(&args).contains(&secret));
    let requests = platform.requests.lock().unwrap();
    let puts: Vec<_> = requests
        .iter()
        .filter(|(_, path, _)| path.ends_with("/apps/by-handle/user-guide"))
        .collect();
    assert_eq!(puts.len(), 3);
    assert_eq!(puts[2].2["dryRun"], true);
    assert_eq!(puts[0].2["clientSecret"], secret);
    assert_eq!(puts[1].2["dryRun"], true);
}

#[test]
fn a_declared_service_user_key_takes_its_secret_from_outside_and_a_changed_secret_replaces_it() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[(
            "research.yaml",
            "schemaVersion: 1
kind: organization
handle: research
name: Research
serviceUsers:
  - name: deployer
    role: creator
    keys:
      - { name: ci, secretFrom: { env: DEPLOYER_KEY }, restrictions: { readOnly: true } }
",
        )],
    );
    let first = format!("lsa_{}", "a".repeat(64));
    let run = |args: &[&str], secret: &str| {
        Command::new(env!("CARGO_BIN_EXE_lightspeed"))
            .current_dir(platform.directory.path())
            .args(args)
            .env(
                "LIGHTSPEED_CONFIG_DIR",
                platform.directory.path().join("config"),
            )
            .env("LIGHTSPEED_API_URL", &platform.endpoint)
            .env("LIGHTSPEED_API_TOKEN", "lsk_fixture")
            .env("DEPLOYER_KEY", secret)
            .output()
            .unwrap()
    };
    let applied = run(&["config", "apply", "-f", &documents], &first);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let put = platform
        .requests
        .lock()
        .unwrap()
        .iter()
        .find(|(method, path, _)| {
            method == "PUT" && path.ends_with("/service-users/su-deployer/credentials")
        })
        .cloned()
        .expect("the key was put");
    assert_eq!(
        put.2,
        json!({"name": "ci", "secret": first, "restrictions": {"readOnly": true}})
    );
    // The same secret again: nothing to do.
    assert!(
        run(&["config", "diff", "-f", &documents], &first)
            .status
            .success()
    );
    // A rotated secret in the secret store replaces the key's secret in place.
    let rotated = run(
        &["config", "diff", "-f", &documents],
        &format!("lsa_{}", "b".repeat(64)),
    );
    assert_eq!(rotated.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rotated.stdout).contains("keys/deployer/ci (secret)"));
}

#[test]
fn a_key_gets_a_new_secret_in_place_only_to_an_explicit_destination() {
    let platform = Platform::start();
    let refused = platform.run(&["platform", "api-key", "replace", "key-id"]);
    assert!(!refused.status.success());
    let shown = platform.success(&["platform", "api-key", "replace", "key-id", "--show-secret"]);
    assert!(shown.contains("lsp_replaced"));
    assert!(
        platform
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(method, path, _)| method == "POST"
                && path == "/api/v1/platform/credentials/key-id/replace")
    );
}

#[test]
fn a_service_user_key_secret_is_generated_without_a_connection() {
    let output = Command::new(env!("CARGO_BIN_EXE_lightspeed"))
        .args(["platform", "api-key", "generate-secret"])
        .env_remove("LIGHTSPEED_API_URL")
        .env("LIGHTSPEED_CONFIG_DIR", tempfile::tempdir().unwrap().path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let secret = String::from_utf8(output.stdout).unwrap();
    assert!(secret.trim().starts_with("lsa_") && secret.trim().len() >= 68);
}

#[test]
fn a_connection_that_may_not_declare_keys_is_told_how_before_anything_is_written() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[(
            "research.yaml",
            "schemaVersion: 1
kind: organization
handle: research
name: Research
serviceUsers:
  - name: deployer
    role: creator
",
        )],
    );
    platform.success(&["config", "apply", "-f", &documents]);
    let documents = write_documents(
        &platform,
        &[(
            "research.yaml",
            "schemaVersion: 1
kind: organization
handle: research
name: Research
serviceUsers:
  - name: deployer
    role: creator
    keys:
      - { name: forbidden, secretFrom: { env: DEPLOYER_KEY } }
",
        )],
    );
    let writes_before = platform
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, _)| method != "GET")
        .count();
    let result = Command::new(env!("CARGO_BIN_EXE_lightspeed"))
        .current_dir(platform.directory.path())
        .args(["config", "apply", "-f", &documents])
        .env(
            "LIGHTSPEED_CONFIG_DIR",
            platform.directory.path().join("config"),
        )
        .env("LIGHTSPEED_API_URL", &platform.endpoint)
        .env("LIGHTSPEED_API_TOKEN", "lsk_fixture")
        .env("DEPLOYER_KEY", format!("lsa_{}", "a".repeat(64)))
        .output()
        .unwrap();
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(report.contains("--allow-service-user-keys"), "{report}");
    let requests = platform.requests.lock().unwrap();
    // Only the dry run was sent: nothing was written.
    let writes: Vec<_> = requests
        .iter()
        .filter(|(method, _, _)| method != "GET")
        .skip(writes_before)
        .collect();
    assert!(
        writes.iter().all(|(_, _, body)| body["dryRun"] == true),
        "{writes:?}"
    );
}

#[test]
fn a_pipeline_key_is_created_to_declare_service_user_keys_only_when_asked() {
    let platform = Platform::start();
    platform.success(&[
        "platform",
        "api-key",
        "create",
        "Pipeline",
        "--allow-service-user-keys",
        "--show-secret",
    ]);
    let requests = platform.requests.lock().unwrap();
    let (_, _, body) = requests
        .iter()
        .find(|(method, path, _)| method == "POST" && path == "/api/v1/platform/credentials")
        .unwrap();
    assert_eq!(body["restrictions"]["allowServiceUserKeys"], true);
}

#[test]
fn enroll_precedes_discovery_and_federated_declarations_round_trip() {
    let platform = Platform::with_platform_admin(true);
    let file = write_documents(
        &platform,
        &[(
            "research.yaml",
            "schemaVersion: 1
kind: organization
handle: research
name: Research
serviceUsers:
  - name: reader
    role: member
    federatedCredentials:
      - issuer: cluster
        subject: research-reader
        restrictions: { readOnly: true }
",
        )],
    );
    let apply = ["config", "apply", "--enroll", "-f", &file, "--json"];
    platform.success(&apply);
    let requests = platform.requests.lock().unwrap().clone();
    assert_eq!(requests[0].1, "/api/v1/organizations/enroll");
    assert_eq!(requests[1].1, "/api/v1/connection");
    let steps: Vec<Value> = serde_json::from_str(&platform.success(&apply)).unwrap();
    assert!(steps.iter().all(|s| s["action"] == "unchanged"));
    let exported: Value = serde_yaml::from_str(&platform.success(&[
        "--organization",
        "org-research",
        "config",
        "export",
        "--kind",
        "organization",
    ]))
    .unwrap();
    assert_eq!(
        exported["serviceUsers"][0]["federatedCredentials"][0],
        json!({"issuer":"cluster","subject":"research-reader","restrictions":{"readOnly":true}})
    );
}

#[test]
fn enrollment_requires_exactly_one_organization_before_contacting_platform() {
    let platform = Platform::with_platform_admin(true);
    let doc = write_documents(
        &platform,
        &[(
            "a.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: declared-work\n",
        )],
    );
    assert!(
        !platform
            .run(&["config", "apply", "--enroll", "-f", &doc])
            .status
            .success()
    );
    assert!(platform.requests.lock().unwrap().is_empty());
}

/// The requests that wrote something, in order, from `from` on.
fn writes_since(platform: &Platform, from: usize) -> Vec<(String, String, Value)> {
    platform
        .requests
        .lock()
        .unwrap()
        .iter()
        .skip(from)
        .filter(|(method, _, _)| method != "GET")
        .cloned()
        .collect()
}

fn request_count(platform: &Platform) -> usize {
    platform.requests.lock().unwrap().len()
}

const RESEARCH_VAULT: &str = "schemaVersion: 1
kind: vault
handle: research-shared
displayName: Research shared
credentials:
  - credentialId: tracker-token
    audience: https://tracker.example.com
appliesTo:
  - { scope: deployment, mode: offered }
  - { scope: organization, organization: ghost, mode: required }
";

#[test]
fn a_vault_document_says_where_the_vault_applies_through_platform() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(&platform, &[("vault.yaml", RESEARCH_VAULT)]);

    // The vault does not exist: everything is created, and the rule for an
    // organization nobody declares is left out with a warning.
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("  create      vault/research-shared"),
        "{report}"
    );
    assert!(
        report.contains("  create      appliesTo/research-shared"),
        "{report}"
    );
    assert!(
        report.contains(
            "  skipped     appliesTo/research-shared: organization ghost does not exist; rule skipped"
        ),
        "{report}"
    );
    assert!(report.contains("1 warning"), "{report}");
    // Strict, the warning stops the command like a conflict.
    let strict = platform.run(&["config", "diff", "--strict", "-f", &documents]);
    assert!(!strict.status.success() && strict.status.code() != Some(2));
    assert!(
        String::from_utf8_lossy(&strict.stdout)
            .contains("  conflict    appliesTo/research-shared: organization ghost does not exist"),
        "{}",
        String::from_utf8_lossy(&strict.stdout)
    );
    let refused = platform.run(&["config", "apply", "--strict", "-f", &documents]);
    assert!(!refused.status.success());
    assert!(writes_since(&platform, 0).is_empty());

    // Applied: the contents first, then the rules, which name the vault by
    // handle and leave the skipped rule out.
    platform.success(&["config", "apply", "-f", &documents]);
    let writes = writes_since(&platform, 0);
    let paths: Vec<(&str, &str)> = writes
        .iter()
        .map(|(method, path, _)| (method.as_str(), path.as_str()))
        .collect();
    let vault_id = "00000000-0000-0000-0000-0000000000b0";
    assert_eq!(
        paths,
        [
            ("POST", "/api/v1/vaults"),
            (
                "PUT",
                &*format!("/api/v1/vaults/{vault_id}/credentials/tracker-token")
            ),
            ("PUT", "/api/v1/platform/vaults/research-shared/rules"),
        ]
    );
    assert_eq!(
        writes[0].2,
        json!({ "handle": "research-shared", "displayName": "Research shared" })
    );
    assert_eq!(
        writes[2].2,
        json!({ "rules": [{ "scope": "deployment", "mode": "offered" }] })
    );

    // Applied again: nothing is written, and the warning stays a warning.
    let before = request_count(&platform);
    let again = platform.run(&["config", "diff", "--json", "-f", &documents]);
    assert_eq!(
        again.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&again.stdout)
    );
    let steps: Vec<Value> = serde_json::from_slice(&again.stdout).unwrap();
    let rules: Vec<&Value> = steps
        .iter()
        .filter(|step| step["section"] == "appliesTo")
        .collect();
    assert_eq!(rules.len(), 2, "{steps:?}");
    assert_eq!(rules[0]["action"], "skipped");
    assert_eq!(rules[1]["action"], "unchanged");
    platform.success(&["config", "apply", "-f", &documents]);
    assert!(writes_since(&platform, before).is_empty());

    // Required instead of offered: a dry run names the universe that gains
    // the vault, and nothing is written before apply.
    let required = RESEARCH_VAULT.replace(
        "{ scope: deployment, mode: offered }",
        "{ scope: deployment, mode: required }",
    );
    let documents = write_documents(&platform, &[("vault.yaml", &required)]);
    let before = request_count(&platform);
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(diff.status.code(), Some(2));
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("  update      appliesTo/research-shared: attaches to existing-work"),
        "{report}"
    );
    let dry_runs = writes_since(&platform, before);
    assert_eq!(dry_runs.len(), 1, "{dry_runs:?}");
    assert_eq!(
        dry_runs[0].1,
        format!("/api/v1/platform/vaults/{vault_id}/rules")
    );
    assert_eq!(
        dry_runs[0].2,
        json!({ "rules": [{ "scope": "deployment", "mode": "required" }], "dryRun": true })
    );

    // Exported through Platform, the vault says where it applies.
    let exported: Value = serde_yaml::from_str(&platform.success(&[
        "config",
        "export",
        "--kind",
        "vault",
        "--vault",
        "research-shared",
    ]))
    .unwrap();
    assert_eq!(exported["kind"], "vault");
    assert_eq!(
        exported["appliesTo"],
        json!([{ "scope": "deployment", "mode": "offered" }])
    );
    assert_eq!(exported["credentials"][0]["credentialId"], "tracker-token");
}

#[test]
fn a_rule_change_the_platform_refuses_is_a_conflict_before_anything_is_written() {
    let platform = Platform::with_platform_admin(true);
    let vault = |rules: &str| {
        write_documents(
            &platform,
            &[(
                "vault.yaml",
                &format!(
                    "schemaVersion: 1\nkind: vault\nhandle: {IN_USE_VAULT}\nappliesTo: {rules}\n"
                ),
            )],
        )
    };
    // Required everywhere, the vault is attached to the existing universe.
    platform.success(&[
        "config",
        "apply",
        "-f",
        &vault("[{ scope: deployment, mode: required }]"),
    ]);
    let before = request_count(&platform);
    // Without rules it would be detached, which the Platform refuses while
    // the universe still refers to it: the dry run says so.
    let documents = vault("[]");
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert!(!diff.status.success() && diff.status.code() != Some(2));
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains(
            "  conflict    appliesTo/in-use: existing-work still uses in-use: mcpServers/tracker refers to it"
        ),
        "{report}"
    );
    let apply = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!apply.status.success());
    let sent = writes_since(&platform, before);
    assert!(!sent.is_empty());
    assert!(
        sent.iter().all(|(_, _, body)| body["dryRun"] == true),
        "{sent:?}"
    );
}

#[test]
fn only_a_platform_admin_applies_a_vault_document_through_platform() {
    let platform = Platform::start();
    let documents = write_documents(&platform, &[("vault.yaml", RESEARCH_VAULT)]);
    let result = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(
        report.contains(
            "  conflict    vault/research-shared: a shared vault is managed by a Platform Admin"
        ),
        "{report}"
    );
    // Nothing of the vault was read or written: only the connection.
    let requests = platform.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|(_, path, _)| path == "/api/v1/connection"),
        "{requests:?}"
    );
}

#[test]
fn a_universe_chooses_the_vaults_it_is_offered_through_platform() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[
            (
                "a-research.yaml",
                "schemaVersion: 1
kind: vault
handle: research-shared
appliesTo:
  - { scope: deployment, mode: offered }
",
            ),
            (
                "b-team.yaml",
                "schemaVersion: 1
kind: vault
handle: team-required
appliesTo:
  - { scope: deployment, mode: required }
",
            ),
            (
                "c-universe.yaml",
                "schemaVersion: 1
kind: universe
handle: existing-work
vaults: [research-shared, team-required, unknown-vault]
",
            ),
        ],
    );
    // The vault documents of the run say what the universe is offered:
    // the required vault and the unknown one are left out with warnings.
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("  skipped     universeVaults/existing-work: team-required is required for existing-work and always attached"),
        "{report}"
    );
    assert!(
        report.contains(
            "  skipped     universeVaults/existing-work: unknown-vault is not offered to existing-work"
        ),
        "{report}"
    );
    assert!(
        report.contains("  update      universeVaults/existing-work: research-shared"),
        "{report}"
    );
    let strict = platform.run(&["config", "apply", "--strict", "-f", &documents]);
    assert!(!strict.status.success());
    assert!(writes_since(&platform, 0).is_empty());

    platform.success(&["config", "apply", "-f", &documents]);
    let writes = writes_since(&platform, 0);
    let paths: Vec<(&str, &str)> = writes
        .iter()
        .map(|(method, path, _)| (method.as_str(), path.as_str()))
        .collect();
    // The vaults and their rules first, then the universe's choice.
    assert_eq!(
        paths,
        [
            ("POST", "/api/v1/vaults"),
            ("PUT", "/api/v1/platform/vaults/research-shared/rules"),
            ("POST", "/api/v1/vaults"),
            ("PUT", "/api/v1/platform/vaults/team-required/rules"),
            (
                "PUT",
                &*format!("/api/v1/platform/universes/{EXISTING}/vaults")
            ),
        ]
    );
    assert_eq!(writes[4].2, json!({ "vaults": ["research-shared"] }));

    // Applied again: the universe's choice is what it chose.
    let before = request_count(&platform);
    let again = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        again.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&again.stdout)
    );
    assert!(writes_since(&platform, before).is_empty());

    // A universe document alone reads what is offered from the Platform.
    let alone = platform.directory.path().join("alone.yaml");
    std::fs::write(
        &alone,
        "schemaVersion: 1\nkind: universe\nhandle: existing-work\nvaults: [team-required]\n",
    )
    .unwrap();
    let alone = alone.to_string_lossy().into_owned();
    let diff = platform.run(&["config", "diff", "-f", &alone]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}{}",
        String::from_utf8_lossy(&diff.stdout),
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("team-required is required for existing-work"),
        "{report}"
    );
    assert!(
        report.contains(
            "  update      universeVaults/existing-work: no shared vaults; detaches research-shared"
        ),
        "{report}"
    );

    // Exported, the universe lists only the vault it chose, not the one
    // its rules require.
    let exported: Value = serde_yaml::from_str(&platform.success(&[
        "--universe",
        "existing-work",
        "config",
        "export",
    ]))
    .unwrap();
    assert_eq!(exported["vaults"], json!(["research-shared"]));
}

#[test]
fn a_new_universe_chooses_its_vaults_once_it_is_created() {
    let platform = Platform::with_platform_admin(true);
    let vault = write_documents(
        &platform,
        &[(
            "vault.yaml",
            "schemaVersion: 1\nkind: vault\nhandle: research-shared\nappliesTo:\n  - { scope: deployment, mode: offered }\n",
        )],
    );
    platform.success(&["config", "apply", "-f", &vault]);
    std::fs::write(
        platform.directory.path().join("universe.yaml"),
        "schemaVersion: 1\nkind: universe\nhandle: new-work\nvaults: [research-shared, nowhere]\n",
    )
    .unwrap();
    let before = request_count(&platform);
    let report = platform.success(&[
        "--organization",
        "organization-a",
        "config",
        "apply",
        "-f",
        "universe.yaml",
    ]);
    // What a universe that does not exist yet is offered, the vault's rules
    // say; a vault with none is left out.
    assert!(
        report
            .contains("  skipped     universeVaults/new-work: nowhere is not offered to new-work"),
        "{report}"
    );
    let writes = writes_since(&platform, before);
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(
        (writes[0].0.as_str(), writes[0].1.as_str()),
        (
            "POST",
            "/api/v1/platform/organizations/organization-a/universes"
        )
    );
    let universe = writes[0].2["universeId"].as_str().unwrap();
    assert_eq!(
        (writes[1].0.as_str(), writes[1].1.as_str()),
        (
            "PUT",
            &*format!("/api/v1/platform/universes/{universe}/vaults")
        )
    );
    assert_eq!(writes[1].2, json!({ "vaults": ["research-shared"] }));
}

/// The vault document of an offered vault that holds `notes-token`.
const NOTES_VAULT: &str = "schemaVersion: 1
kind: vault
handle: notes-shared
credentials:
  - credentialId: notes-token
    audience: https://tracker.example.com
appliesTo:
  - { scope: deployment, mode: offered }
";

#[test]
fn a_universe_refers_to_a_vault_it_newly_chooses_in_the_same_run() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[
            ("a-notes.yaml", NOTES_VAULT),
            (
                "b-universe.yaml",
                "schemaVersion: 1
kind: universe
handle: existing-work
vaults: [notes-shared]
mcpServers:
  - serverId: notes
    serverUrl: https://tracker.example.com/notes
    defaultServerLabel: notes
    headers:
      x-api-key: { type: credential, credentialId: notes-token }
",
            ),
        ],
    );
    // The universe does not use the vault yet: the reference is found in
    // what the vault document declares, in the vault the universe chooses.
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains(
            "  create      mcpServers/notes: credentials/notes-token from vault notes-shared"
        ),
        "{report}"
    );

    // Applied in one run: the vault, then the choice, then the reference,
    // which the Platform writes as the universe document's.
    platform.success(&["config", "apply", "-f", &documents]);
    let writes: Vec<_> = writes_since(&platform, 0)
        .into_iter()
        .filter(|(_, _, body)| body["dryRun"] != true)
        .collect();
    let paths: Vec<(&str, &str)> = writes
        .iter()
        .map(|(method, path, _)| (method.as_str(), path.as_str()))
        .collect();
    let vault_id = "00000000-0000-0000-0000-0000000000b0";
    assert_eq!(
        paths,
        [
            ("POST", "/api/v1/vaults"),
            (
                "PUT",
                &*format!("/api/v1/vaults/{vault_id}/credentials/notes-token")
            ),
            ("PUT", "/api/v1/platform/vaults/notes-shared/rules"),
            (
                "PUT",
                &*format!("/api/v1/platform/universes/{EXISTING}/vaults")
            ),
            (
                "PUT",
                &*format!("/api/v1/platform/universes/{EXISTING}/document")
            ),
        ]
    );
    assert_eq!(writes[3].2, json!({ "vaults": ["notes-shared"] }));
    assert_eq!(writes[4].2["stage"], "rest");
    assert_eq!(writes[4].2["content"]["mcpServers"][0]["serverId"], "notes");
}

#[test]
fn a_choice_the_run_stops_offering_is_not_kept_while_the_universe_changes() {
    let platform = Platform::with_platform_admin(true);
    let vault = |handle: &str, rules: &str| {
        format!("schemaVersion: 1\nkind: vault\nhandle: {handle}\nappliesTo: {rules}\n")
    };
    let universe = |vaults: &str| {
        format!("schemaVersion: 1\nkind: universe\nhandle: existing-work\nvaults: {vaults}\n")
    };
    let offered = "[{ scope: deployment, mode: offered }]";
    platform.success(&[
        "config",
        "apply",
        "-f",
        &write_documents(
            &platform,
            &[
                ("a-old.yaml", &vault("old-shared", offered)),
                ("c-universe.yaml", &universe("[old-shared]")),
            ],
        ),
    ]);
    let before = request_count(&platform);
    // One run stops offering the vault the universe chose and offers
    // another, which the universe chooses instead. The rules are put
    // first, so the vault that goes is no longer offered when the choice
    // is put, and no choice may still list it.
    let documents = write_documents(
        &platform,
        &[
            ("a-old.yaml", &vault("old-shared", "[]")),
            ("b-new.yaml", &vault("new-shared", offered)),
            ("c-universe.yaml", &universe("[new-shared]")),
        ],
    );
    platform.success(&["config", "apply", "-f", &documents]);
    let choices: Vec<Value> = writes_since(&platform, before)
        .into_iter()
        .filter(|(_, path, _)| *path == format!("/api/v1/platform/universes/{EXISTING}/vaults"))
        .map(|(_, _, body)| body)
        .collect();
    assert_eq!(choices, [json!({ "vaults": ["new-shared"] })]);
}

#[test]
fn one_organization_named_by_handle_and_by_id_is_one_rule_twice() {
    let platform = Platform::with_platform_admin(true);
    platform.success(&[
        "config",
        "apply",
        "-f",
        &write_documents(
            &platform,
            &[(
                "team.yaml",
                "schemaVersion: 1\nkind: organization\nhandle: team\nname: Team\n",
            )],
        ),
    ]);
    std::fs::write(
        platform.directory.path().join("vault.yaml"),
        "schemaVersion: 1
kind: vault
handle: team-shared
appliesTo:
  - { scope: organization, organization: team, mode: offered }
  - { scope: organization, organization: org-team, mode: required }
",
    )
    .unwrap();
    let before = request_count(&platform);
    let diff = platform.run(&["config", "diff", "-f", "vault.yaml"]);
    assert!(!diff.status.success() && diff.status.code() != Some(2));
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains(
            "  conflict    appliesTo/team-shared: organizations team and org-team are the same organization"
        ),
        "{report}"
    );
    assert!(writes_since(&platform, before).is_empty());
}

/// A template every universe has, with a profile kept in its own file and
/// a rule for an organization nobody declares.
const ANALYST_TEMPLATE: &str = "schemaVersion: 1
kind: template
handle: analyst-tools
displayName: Analyst tools
tags: [mcp, data]
appliesTo:
  - { scope: deployment, mode: required }
  - { scope: organization, organization: ghost, mode: required, takeOver: true }
credentials:
  - credentialId: warehouse-token
    audience: https://warehouse.example.com
mcpServers:
  - serverId: warehouse
    serverUrl: https://warehouse.example.com/mcp
    defaultServerLabel: warehouse
    headers:
      x-api-key: { type: credential, credentialId: warehouse-token }
  - serverId: tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
profiles:
  - file: reviewer.json
";

fn write_template(platform: &Platform, text: &str) -> String {
    let documents = write_documents(platform, &[("template.yaml", text)]);
    std::fs::write(
        std::path::Path::new(&documents).join("reviewer.json"),
        r#"{"profileId":"reviewer","displayName":"Reviewer"}"#,
    )
    .unwrap();
    documents
}

#[test]
fn a_template_document_is_stored_through_platform_and_applied_again_without_a_write() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_template(&platform, ANALYST_TEMPLATE);

    // The template does not exist: the dry run shows the universes it
    // reaches and what each entry would do there, and nothing is stored.
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("  create      template/analyst-tools\n      existing-work: installed, create mcpServers/warehouse, skip mcpServers/tracker (held by a resource no template owns)"),
        "{report}"
    );
    assert!(
        report.contains(
            "  skipped     appliesTo/analyst-tools: organization ghost does not exist; rule skipped"
        ),
        "{report}"
    );
    let dry_runs = writes_since(&platform, 0);
    assert_eq!(dry_runs.len(), 1, "{dry_runs:?}");
    assert_eq!(dry_runs[0].1, "/api/v1/platform/templates/analyst-tools");
    assert_eq!(dry_runs[0].2["dryRun"], true);
    // Strict, the rule left out stops the command.
    let strict = platform.run(&["config", "apply", "--strict", "-f", &documents]);
    assert!(!strict.status.success());
    assert!(
        writes_since(&platform, 0)
            .iter()
            .all(|(_, _, body)| body["dryRun"] == true)
    );

    // Applied: one put with the whole template, its include inlined and
    // the skipped rule left out.
    let before = request_count(&platform);
    let report = platform.success(&["config", "apply", "-f", &documents]);
    assert!(
        report.contains("  created     template/analyst-tools"),
        "{report}"
    );
    let writes = writes_since(&platform, before);
    let put = writes
        .iter()
        .find(|(_, _, body)| body["dryRun"] != true)
        .expect("the template was put");
    assert_eq!(put.1, "/api/v1/platform/templates/analyst-tools");
    assert_eq!(
        put.2["rules"],
        json!([{ "scope": "deployment", "mode": "required" }])
    );
    assert_eq!(put.2["content"]["displayName"], "Analyst tools");
    assert_eq!(put.2["content"]["tags"], json!(["mcp", "data"]));
    assert_eq!(
        put.2["content"]["profiles"],
        json!([{ "profileId": "reviewer", "displayName": "Reviewer" }])
    );
    assert_eq!(
        put.2["content"]["credentials"],
        json!([{ "credentialId": "warehouse-token", "audience": "https://warehouse.example.com" }])
    );
    assert_eq!(put.2["content"]["mcpServers"][0]["serverId"], "warehouse");

    // Applied again: unchanged, and nothing is sent.
    let before = request_count(&platform);
    let again = platform.run(&["config", "diff", "--json", "-f", &documents]);
    assert_eq!(
        again.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&again.stdout)
    );
    let steps: Vec<Value> = serde_json::from_slice(&again.stdout).unwrap();
    let template = steps
        .iter()
        .find(|step| step["section"] == "template")
        .unwrap();
    assert_eq!(template["action"], "unchanged", "{steps:?}");
    platform.success(&["config", "apply", "-f", &documents]);
    assert!(writes_since(&platform, before).is_empty());

    // Without `appliesTo` the rules are kept: only the content is sent.
    let described = ANALYST_TEMPLATE
        .replace(
            "appliesTo:\n  - { scope: deployment, mode: required }\n  - { scope: organization, organization: ghost, mode: required, takeOver: true }\n",
            "",
        )
        .replace(
            "displayName: Analyst tools\n",
            "displayName: Analyst tools\ndescription: Warehouse access.\n",
        );
    let documents = write_template(&platform, &described);
    let before = request_count(&platform);
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(diff.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&diff.stdout)
            .contains("  update      template/analyst-tools (description)"),
        "{}",
        String::from_utf8_lossy(&diff.stdout)
    );
    platform.success(&["config", "apply", "-f", &documents]);
    let writes = writes_since(&platform, before);
    assert!(
        writes
            .iter()
            .all(|(_, _, body)| body.get("rules").is_none())
    );
    let put = writes.last().unwrap();
    assert_eq!(put.2["content"]["description"], "Warehouse access.");

    // Exported, the template applies without changes and keeps its rules.
    let exported = platform.success(&[
        "config",
        "export",
        "--kind",
        "template",
        "--template",
        "analyst-tools",
    ]);
    let document: Value = serde_yaml::from_str(&exported).unwrap();
    assert_eq!(document["kind"], "template");
    assert_eq!(document["handle"], "analyst-tools");
    assert_eq!(document["description"], "Warehouse access.");
    assert_eq!(
        document["appliesTo"],
        json!([{ "scope": "deployment", "mode": "required" }])
    );
    assert_eq!(document["profiles"][0]["displayName"], "Reviewer");
    assert!(exported.contains("- serverId: warehouse\n"), "{exported}");
    let reexported = write_documents(&platform, &[("template.yaml", &exported)]);
    let before = request_count(&platform);
    let diff = platform.run(&["config", "diff", "-f", &reexported]);
    assert_eq!(
        diff.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&diff.stdout)
    );
    assert!(writes_since(&platform, before).is_empty());
}

#[test]
fn a_template_with_a_secret_is_refused_before_any_request() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_template(
        &platform,
        &ANALYST_TEMPLATE.replace(
            "    audience: https://warehouse.example.com\n",
            "    audience: https://warehouse.example.com\n    secretFrom: { env: WAREHOUSE_TOKEN }\n",
        ),
    );
    let result = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!result.status.success());
    let message = String::from_utf8_lossy(&result.stderr);
    assert!(
        message.contains("credentials/warehouse-token: a template never carries a secret"),
        "{message}"
    );
    let requests = platform.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|(_, path, _)| path == "/api/v1/connection"),
        "{requests:?}"
    );
}

#[test]
fn only_a_platform_admin_applies_a_template_document() {
    let platform = Platform::start();
    let documents = write_template(&platform, ANALYST_TEMPLATE);
    let result = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(
        report.contains(
            "  conflict    template/analyst-tools: a template is managed by a Platform Admin"
        ),
        "{report}"
    );
    assert!(writes_since(&platform, 0).is_empty());
}

/// A vault document and a template document in one directory.
fn write_vault_and_template(platform: &Platform) -> String {
    write_template(platform, ANALYST_TEMPLATE);
    write_documents(platform, &[("vault.yaml", RESEARCH_VAULT)])
}

#[test]
fn a_deployment_workload_applies_vault_and_template_documents() {
    let platform = Platform::deployment_workload(&["manageVaults", "manageTemplates"]);
    // It connects as a pipeline does, from a token file, and needs no
    // organization or universe.
    let status = platform.success(&["connect", "status"]);
    assert!(
        status.contains("Principal: config-pipeline (deploymentWorkload, config-pipeline)"),
        "{status}"
    );
    assert!(
        status.contains("Deployment permissions: manageVaults, manageTemplates"),
        "{status}"
    );
    assert!(status.contains("Authentication: Federated"), "{status}");

    let documents = write_vault_and_template(&platform);
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = platform.success(&["config", "apply", "-f", &documents]);
    assert!(
        report.contains("  created     vault/research-shared"),
        "{report}"
    );
    assert!(
        report.contains("  created     template/analyst-tools"),
        "{report}"
    );
    let written: Vec<(String, String)> = writes_since(&platform, 0)
        .into_iter()
        .filter(|(_, _, body)| body["dryRun"] != true)
        .map(|(method, path, _)| (method, path))
        .collect();
    for wanted in [
        ("POST", "/api/v1/vaults"),
        ("PUT", "/api/v1/platform/vaults/research-shared/rules"),
        ("PUT", "/api/v1/platform/templates/analyst-tools"),
    ] {
        assert!(
            written
                .iter()
                .any(|(method, path)| (method.as_str(), path.as_str()) == wanted),
            "{wanted:?} in {written:?}"
        );
    }
    // Applied again, nothing changes.
    let again = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        again.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&again.stdout)
    );
}

const PERSONAL_ORGANIZATION: &str = "schemaVersion: 1
kind: organization
handle: office
personal: {name: Alice, email: alice@example.test}
";
const PERSONAL_UNIVERSE: &str = "schemaVersion: 1
kind: universe
handle: declared-office
organization: office
";

#[test]
fn personal_organization_precedes_its_universe_and_reapplication_is_a_no_op() {
    let platform =
        Platform::deployment_workload(&["managePersonalUniverses", "provisionCompanyUsers"]);
    let documents = write_documents(
        &platform,
        &[
            (
                "a.yaml",
                &format!("{PERSONAL_UNIVERSE}environmentProviders: [{{providerId: incus}}]\n"),
            ),
            ("b.yaml", PERSONAL_ORGANIZATION),
        ],
    );
    let diff = platform.run(&["config", "diff", "--json", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    assert!(writes(&platform).is_empty());
    let report = String::from_utf8(diff.stdout).unwrap();
    assert!(!report.contains("alice@example.test"), "{report}");
    let apply = ["config", "apply", "--json", "-f", &documents];
    platform.success(&apply);
    let calls = writes(&platform);
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[0].1, "/api/v1/platform/organizations/personal");
    assert_eq!(
        calls[0].2,
        json!({"handle":"office","personal":{"name":"Alice","email":"alice@example.test"}})
    );
    assert_eq!(
        calls[1].1,
        "/api/v1/platform/organizations/org-office/universes"
    );
    assert!(calls[1].2.get("initialOwner").is_none());
    let universe = calls[1].2["universeId"].as_str().unwrap();
    assert_eq!(
        calls[2].1,
        format!("/api/v1/platform/universes/{universe}/environment-providers")
    );
    assert_eq!(calls[2].2, json!({"providerIds":["incus"]}));
    let again: Vec<Value> = serde_json::from_str(&platform.success(&apply)).unwrap();
    assert!(
        again.iter().all(|step| step["action"] == "unchanged"),
        "{again:?}"
    );
    assert_eq!(writes(&platform), calls);
    // Replacing the person in a declaration must never update the universe.
    write_documents(
        &platform,
        &[("b.yaml", &PERSONAL_ORGANIZATION.replace("alice@", "bob@"))],
    );
    let refused = platform.run(&apply);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stdout).contains("personal owner mismatch"),
        "{refused:?}"
    );
    assert_eq!(writes(&platform), calls);
}

#[test]
fn personal_document_alias_pins_the_existing_organization_across_applies() {
    let platform = Platform::deployment_workload(&["managePersonalUniverses"]);
    let documents = write_documents(
        &platform,
        &[
            ("work.yaml", PERSONAL_UNIVERSE),
            (
                "person.yaml",
                "schemaVersion: 1\nkind: organization\nhandle: office\npersonal: { userId: existing }\n",
            ),
        ],
    );
    let apply = ["config", "apply", "-f", &documents];
    platform.success(&apply);
    platform.success(&apply);
    let calls = writes(&platform);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(
        calls[0].1,
        "/api/v1/platform/organizations/org-original/universes"
    );
    // The universe cannot silently move to a different home.
    write_documents(&platform, &[("person.yaml", PERSONAL_ORGANIZATION)]);
    let refused = platform.run(&apply);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stdout).contains("universes do not move"),
        "{refused:?}"
    );
    assert_eq!(writes(&platform), calls);
}

#[test]
fn different_personal_references_resolving_to_one_organization_stop_before_writes() {
    let platform =
        Platform::deployment_workload(&["managePersonalUniverses", "provisionCompanyUsers"]);
    let documents = write_documents(
        &platform,
        &[
            (
                "one.yaml",
                "schemaVersion: 1\nkind: organization\nhandle: office\npersonal: { userId: existing }\n",
            ),
            (
                "two.yaml",
                "schemaVersion: 1\nkind: organization\nhandle: home\npersonal: { externalId: directory-existing }\n",
            ),
            ("universe.yaml", PERSONAL_UNIVERSE),
        ],
    );
    let refused = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("same personal organization"),
        "{refused:?}"
    );
    assert!(writes(&platform).is_empty());
}

#[test]
fn personal_organizations_refuse_enrollment_and_an_initial_owner_override() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[
            ("office.yaml", PERSONAL_ORGANIZATION),
            ("universe.yaml", PERSONAL_UNIVERSE),
        ],
    );
    let enrollment = platform.run(&["config", "apply", "--enroll", "-f", &documents]);
    assert!(!enrollment.status.success());
    assert!(platform.requests.lock().unwrap().is_empty());
    let other = platform.run(&["config", "apply", "--owner-user", "other", "-f", &documents]);
    assert!(!other.status.success());
    assert!(
        String::from_utf8_lossy(&other.stderr).contains("initial Owner"),
        "{other:?}"
    );
    assert!(writes(&platform).is_empty());
}

#[test]
fn personal_organizations_require_management_permission_before_preview() {
    let platform = Platform::deployment_workload(&["provisionCompanyUsers"]);
    let documents = write_documents(&platform, &[("office.yaml", PERSONAL_ORGANIZATION)]);
    let result = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("managePersonalUniverses"),
        "{result:?}"
    );
    assert!(
        !platform
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(_, path, _)| path.ends_with("/organizations/personal"))
    );
}

#[test]
fn personal_organization_rules_use_the_same_id_for_new_and_aliased_homes() {
    let platform = Platform::with_platform_admin(true);
    let template = "schemaVersion: 1\nkind: template\nhandle: assistant\nappliesTo: [{scope: organization, organization: office, mode: required}]\n";
    let documents = write_documents(
        &platform,
        &[
            ("office.yaml", PERSONAL_ORGANIZATION),
            ("template.yaml", template),
        ],
    );
    platform.success(&["config", "apply", "-f", &documents]);
    let calls = writes(&platform);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[1].2["rules"][0]["organization"], "org-office");
    // A new local handle for the same person still matches the existing
    // rule, and the universe sees that rule under the new handle.
    write_documents(
        &platform,
        &[
            (
                "office.yaml",
                &PERSONAL_ORGANIZATION.replace("office", "alias"),
            ),
            ("template.yaml", &template.replace("office", "alias")),
            (
                "universe.yaml",
                &format!(
                    "{}templates: [assistant]\n",
                    PERSONAL_UNIVERSE.replace("organization: office", "organization: alias")
                ),
            ),
        ],
    );
    let report = platform.success(&["config", "apply", "-f", &documents]);
    assert!(
        report.contains("assistant is required for declared-office"),
        "{report}"
    );
    let after = writes(&platform);
    assert_eq!(after.len(), 3, "{after:?}");
    assert_eq!(
        after[2].1,
        "/api/v1/platform/organizations/org-office/universes"
    );
}

#[test]
fn a_new_personal_universe_sees_same_run_personal_template_rules() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[
            ("office.yaml", PERSONAL_ORGANIZATION),
            (
                "template.yaml",
                "schemaVersion: 1\nkind: template\nhandle: assistant\nappliesTo: [{scope: personalOrganizations, mode: required}]\n",
            ),
            (
                "work.yaml",
                &format!("{PERSONAL_UNIVERSE}templates: [assistant]\n"),
            ),
        ],
    );
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(diff.status.code(), Some(2), "{diff:?}");
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("assistant is required for declared-office"),
        "{report}"
    );
    assert!(writes(&platform).is_empty());
}

#[test]
fn a_deployment_workload_that_manages_personal_universes_cannot_configure_shared_organizations() {
    let platform = Platform::deployment_workload(&["managePersonalUniverses"]);
    let universe = write_documents(
        &platform,
        &[(
            "universe.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: new-work\n",
        )],
    );
    // The Platform decides whether the organization is personal; the CLI
    // plans the document and names no first Owner.
    platform.success(&[
        "--organization",
        "organization-a",
        "config",
        "apply",
        "-f",
        &universe,
    ]);
    {
        let requests = platform.requests.lock().unwrap();
        let created = requests
            .iter()
            .find(|(method, _, _)| method == "POST")
            .expect("universe creation");
        assert_eq!(
            created.1,
            "/api/v1/platform/organizations/organization-a/universes"
        );
        assert!(created.2.get("initialOwner").is_none(), "{}", created.2);
    }
    let organization = std::path::Path::new(&write_documents(
        &platform,
        &[("organization.yaml", ORGANIZATION_DOCUMENT)],
    ))
    .join("organization.yaml");
    let result = platform.run(&["config", "apply", "-f", organization.to_str().unwrap()]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(
        report.contains("  conflict    organization/research: a deployment workload cannot configure shared organizations"),
        "{report}{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn a_deployment_workloads_organization_and_universe_documents_fail_before_any_write() {
    let platform = Platform::deployment_workload(&["manageVaults", "manageTemplates"]);
    write_vault_and_template(&platform);
    let documents = write_documents(
        &platform,
        &[
            ("organization.yaml", ORGANIZATION_DOCUMENT),
            (
                "universe.yaml",
                "schemaVersion: 1\nkind: universe\nhandle: new-work\n",
            ),
        ],
    );
    let result = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    for document in ["organization/research", "universe/new-work"] {
        assert!(
            report.contains(&format!(
                "  conflict    {document}: a deployment workload has no organization or universe access and applies only vault and template documents"
            )),
            "{report}"
        );
    }
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("nothing was written"),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    // Only dry runs were sent, and nothing of the organization or the
    // universe was even read.
    let writes = writes_since(&platform, 0);
    assert!(
        writes.iter().all(|(_, _, body)| body["dryRun"] == true),
        "{writes:?}"
    );
    let requests = platform.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|(_, path, _)| !path.contains("new-work") && !path.contains("/research/")),
        "{requests:?}"
    );
}

#[test]
fn a_deployment_workload_without_manage_vaults_is_told_so_for_a_vault_document() {
    let platform = Platform::deployment_workload(&["manageTemplates"]);
    let documents = write_vault_and_template(&platform);
    let result = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(
        report.contains(
            "  conflict    vault/research-shared: a shared vault needs the manageVaults deployment permission, which this deployment workload does not hold"
        ),
        "{report}"
    );
    // The template it may apply is planned; nothing is written.
    assert!(
        !report.contains("conflict    template/analyst-tools"),
        "{report}"
    );
    let writes = writes_since(&platform, 0);
    assert!(
        writes.iter().all(|(_, _, body)| body["dryRun"] == true),
        "{writes:?}"
    );
    // Nothing of the vault was read.
    let requests = platform.requests.lock().unwrap();
    assert!(
        requests.iter().all(|(_, path, _)| !path.contains("vaults")),
        "{requests:?}"
    );
}

#[test]
fn a_deployment_workload_without_manage_templates_is_told_so_for_a_template_document() {
    let platform = Platform::deployment_workload(&["manageVaults"]);
    let documents = write_template(&platform, ANALYST_TEMPLATE);
    let result = platform.run(&["config", "apply", "-f", &documents]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(
        report.contains(
            "  conflict    template/analyst-tools: a template needs the manageTemplates deployment permission, which this deployment workload does not hold"
        ),
        "{report}"
    );
    assert!(writes_since(&platform, 0).is_empty());
}

#[test]
fn discovery_without_deployment_actions_falls_back_to_platform_admin() {
    // An older Platform reports no `deploymentActions`: a Platform Admin
    // plans vault and template documents, and anyone else is refused.
    let admin = Platform::with_platform_admin(true);
    let documents = write_vault_and_template(&admin);
    let diff = admin.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("  create      vault/research-shared"),
        "{report}"
    );
    assert!(
        report.contains("  create      template/analyst-tools"),
        "{report}"
    );

    let person = Platform::with_platform_admin(false);
    let documents = write_vault_and_template(&person);
    let diff = person.run(&["config", "diff", "-f", &documents]);
    assert!(!diff.status.success() && diff.status.code() != Some(2));
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains(
            "  conflict    vault/research-shared: a shared vault is managed by a Platform Admin"
        ),
        "{report}"
    );
    assert!(
        report.contains(
            "  conflict    template/analyst-tools: a template is managed by a Platform Admin"
        ),
        "{report}"
    );
}

#[test]
fn a_universe_links_offered_templates_and_never_manages_what_a_template_owns() {
    let platform = Platform::with_platform_admin(true);
    let template = |handle: &str, mode: &str, server: &str| {
        format!(
            "schemaVersion: 1\nkind: template\nhandle: {handle}\nappliesTo:\n  - {{ scope: deployment, mode: {mode} }}\nmcpServers:\n  - {{ serverId: {server}, serverUrl: \"https://{server}.example.com/mcp\", defaultServerLabel: {server} }}\n"
        )
    };
    platform.success(&[
        "config",
        "apply",
        "-f",
        &write_documents(
            &platform,
            &[
                (
                    "a-runbooks.yaml",
                    &template("runbooks", "offered", "runbooks"),
                ),
                ("b-base.yaml", &template("base", "required", "warehouse")),
            ],
        ),
    ]);
    let universe = |rest: &str| {
        let path = platform.directory.path().join("universe.yaml");
        std::fs::write(
            &path,
            format!("schemaVersion: 1\nkind: universe\nhandle: existing-work\n{rest}"),
        )
        .unwrap();
        path.to_string_lossy().into_owned()
    };

    // The offered template is linked; the required one and an unknown one
    // are left out with warnings, and the dry run shows what the link writes.
    let documents = universe("templates: [runbooks, base, ghost]\n");
    let before = request_count(&platform);
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = String::from_utf8_lossy(&diff.stdout);
    for expected in [
        "  skipped     universeTemplates/existing-work: base is required for existing-work and always installed; left out of `templates`",
        "  skipped     universeTemplates/existing-work: ghost is not offered to existing-work; left out of `templates`",
        "  update      universeTemplates/existing-work: installs runbooks\n      existing-work: installed, create mcpServers/runbooks",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    assert!(
        writes_since(&platform, before)
            .iter()
            .all(|(_, _, body)| body["dryRun"] == true)
    );
    let strict = platform.run(&["config", "apply", "--strict", "-f", &documents]);
    assert!(!strict.status.success());

    let before = request_count(&platform);
    platform.success(&["config", "apply", "-f", &documents]);
    let writes: Vec<_> = writes_since(&platform, before)
        .into_iter()
        .filter(|(_, _, body)| body["dryRun"] != true)
        .collect();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        writes[0].1,
        format!("/api/v1/platform/universes/{EXISTING}/templates")
    );
    assert_eq!(
        writes[0].2,
        json!({ "templates": [{ "template": "runbooks" }] })
    );
    // Linked: applied again, nothing is sent.
    let before = request_count(&platform);
    let again = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        again.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&again.stdout)
    );
    assert!(writes_since(&platform, before).is_empty());

    // An entry whose id a template owns is a conflict, even one that
    // matches what the template wrote.
    let owned = universe(
        "mcpServers:\n  - { serverId: warehouse, serverUrl: \"https://warehouse.example.com/mcp\", defaultServerLabel: warehouse }\n",
    );
    let before = request_count(&platform);
    let refused = platform.run(&["config", "apply", "-f", &owned]);
    assert!(!refused.status.success());
    let report = String::from_utf8_lossy(&refused.stdout);
    assert!(
        report.contains(
            "  conflict    mcpServers/warehouse: template base manages it in this universe"
        ),
        "{report}"
    );
    assert!(
        writes_since(&platform, before)
            .iter()
            .all(|(_, _, body)| body["dryRun"] == true)
    );

    // Exported, the universe lists the template it chose, not the one its
    // rules require.
    let exported: Value = serde_yaml::from_str(&platform.success(&[
        "--universe",
        "existing-work",
        "config",
        "export",
    ]))
    .unwrap();
    assert_eq!(exported["templates"], json!(["runbooks"]));

    // Left out of the list, the template is uninstalled.
    let documents = universe("templates: []\n");
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(diff.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&diff.stdout).contains(
            "  update      universeTemplates/existing-work: uninstalls runbooks: what it manages is removed"
        ),
        "{}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

/// A template every universe has, owning one MCP server.
fn base_template(mode: &str) -> String {
    format!(
        "schemaVersion: 1\nkind: template\nhandle: base\nappliesTo:\n  - {{ scope: deployment, mode: {mode} }}\nmcpServers:\n  - {{ serverId: warehouse, serverUrl: \"https://warehouse.example.com/mcp\", defaultServerLabel: warehouse }}\n"
    )
}

#[test]
fn a_created_universe_never_overwrites_what_its_required_templates_wrote() {
    let platform = Platform::with_platform_admin(true);
    platform.success(&[
        "config",
        "apply",
        "-f",
        &write_documents(&platform, &[("base.yaml", &base_template("required"))]),
    ]);
    let path = platform.directory.path().join("new-work.yaml");
    std::fs::write(
        &path,
        "schemaVersion: 1\nkind: universe\nhandle: new-work\nmcpServers:\n  - { serverId: warehouse, serverUrl: \"https://other.example.com/mcp\", defaultServerLabel: warehouse }\n",
    )
    .unwrap();
    let before = request_count(&platform);
    let result = platform.run(&[
        "--organization",
        "organization-a",
        "config",
        "apply",
        "-f",
        path.to_str().unwrap(),
    ]);
    assert!(!result.status.success());
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(
        report.contains(
            "  conflict    mcpServers/warehouse: template base manages it in this universe"
        ),
        "{report}"
    );
    let message = String::from_utf8_lossy(&result.stderr);
    assert!(
        message.contains("created with its required templates"),
        "{message}"
    );
    // The universe was created, and the server the template wrote was
    // left alone.
    let writes = writes_since(&platform, before);
    assert!(
        writes
            .iter()
            .any(|(method, path, _)| method == "POST" && path.ends_with("/universes")),
        "{writes:?}"
    );
    assert!(
        writes
            .iter()
            .all(|(_, path, _)| !path.contains("/mcp/servers/")),
        "{writes:?}"
    );
}

#[test]
fn a_universe_keeps_a_template_the_same_run_turns_from_required_to_offered() {
    let platform = Platform::with_platform_admin(true);
    platform.success(&[
        "config",
        "apply",
        "-f",
        &write_documents(&platform, &[("base.yaml", &base_template("required"))]),
    ]);
    // One run offers the template instead and has the universe keep it. The
    // Platform still requires it, so no dry run of the link is asked of it.
    let documents = write_documents(
        &platform,
        &[
            ("base.yaml", &base_template("offered")),
            (
                "universe.yaml",
                "schemaVersion: 1\nkind: universe\nhandle: existing-work\ntemplates: [base]\n",
            ),
        ],
    );
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}{}",
        String::from_utf8_lossy(&diff.stdout),
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("  update      universeTemplates/existing-work: installs base"),
        "{report}"
    );
    let before = request_count(&platform);
    platform.success(&["config", "apply", "-f", &documents]);
    let writes: Vec<_> = writes_since(&platform, before)
        .into_iter()
        .filter(|(_, _, body)| body["dryRun"] != true)
        .collect();
    assert_eq!(
        writes
            .last()
            .map(|(_, path, body)| (path.clone(), body.clone())),
        Some((
            format!("/api/v1/platform/universes/{EXISTING}/templates"),
            json!({ "templates": [{ "template": "base" }] })
        )),
        "{writes:?}"
    );
}

/// A universe document with a credential whose secret the CLI sets and an
/// MCP server that uses it.
const MANAGED_UNIVERSE: &str = "schemaVersion: 1
kind: universe
handle: existing-work
credentials:
  - credentialId: new-token
    audience: https://tracker.example.com
    secretFrom: { file: token.txt }
mcpServers:
  - serverId: tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
    headers:
      x-api-key: { type: credential, credentialId: new-token }
";

fn write_universe(platform: &Platform, text: &str) -> String {
    let path = platform.directory.path().join("universe.yaml");
    std::fs::write(&path, text).unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn a_universe_document_is_applied_by_the_platform_in_stages_around_its_secrets() {
    let platform = Platform::start();
    std::fs::write(platform.directory.path().join("token.txt"), "s3cret").unwrap();
    let document = write_universe(&platform, MANAGED_UNIVERSE);

    // The diff is the Platform's dry run, in the planner's lines.
    let diff = platform.run(&["config", "diff", "-f", &document]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report = String::from_utf8_lossy(&diff.stdout);
    for expected in [
        "  create      universeDocument/existing-work\n",
        "  create      credentials/new-token\n",
        "  update      mcpServers/tracker: the document takes over the universe's own resource\n",
        "  3 to change, 0 unchanged",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    let sent: Vec<_> = writes_since(&platform, 0);
    assert!(
        sent.iter().all(|(_, _, body)| body["dryRun"] == true),
        "{sent:?}"
    );
    let content = &sent[0].2["content"];
    assert!(sent[0].2.get("stage").is_none(), "{sent:?}");
    assert_eq!(
        content["credentials"],
        json!([{ "credentialId": "new-token", "audience": "https://tracker.example.com" }]),
        "a secret source never reaches the Platform"
    );

    // Applied: the credentials, then their secrets, then the rest.
    let before = request_count(&platform);
    let applied = platform.success(&["config", "apply", "-f", &document]);
    assert!(
        applied.contains("  created     credentials/new-token"),
        "{applied}"
    );
    assert!(
        applied.contains("  updated     mcpServers/tracker"),
        "{applied}"
    );
    let writes: Vec<_> = writes_since(&platform, before)
        .into_iter()
        .filter(|(_, _, body)| body["dryRun"] != true)
        .collect();
    let document_path = format!("/api/v1/platform/universes/{EXISTING}/document");
    let paths: Vec<(&str, &str)> = writes
        .iter()
        .map(|(method, path, _)| (method.as_str(), path.as_str()))
        .collect();
    assert_eq!(
        paths,
        [
            ("PUT", document_path.as_str()),
            (
                "PUT",
                &*format!("/api/v1/vaults/{EXISTING}/credentials/new-token")
            ),
            ("PUT", document_path.as_str()),
        ]
    );
    assert_eq!(writes[0].2["stage"], "credentials");
    assert_eq!(writes[1].2["secret"], "s3cret");
    assert_eq!(writes[1].2["audience"], "https://tracker.example.com");
    assert_eq!(writes[2].2["stage"], "rest");

    // Applied again, nothing is written.
    let before = request_count(&platform);
    let again = platform.run(&["config", "diff", "-f", &document]);
    assert_eq!(
        again.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&again.stdout)
    );
    assert!(
        writes_since(&platform, before)
            .iter()
            .all(|(_, _, body)| body["dryRun"] == true)
    );

    // What the document manages is exported as the universe's own.
    let exported: Value = serde_yaml::from_str(&platform.success(&[
        "--universe",
        "existing-work",
        "config",
        "export",
    ]))
    .unwrap();
    assert!(
        exported["mcpServers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|server| server["serverId"] == "tracker"),
        "{exported}"
    );
    assert!(exported.get("starter").is_none(), "{exported}");

    // An empty section removes what the document managed there.
    let emptied = write_universe(
        &platform,
        &MANAGED_UNIVERSE.replace(
            "mcpServers:\n  - serverId: tracker\n    serverUrl: https://tracker.example.com/mcp\n    defaultServerLabel: tracker\n    headers:\n      x-api-key: { type: credential, credentialId: new-token }\n",
            "mcpServers: []\n",
        ),
    );
    let diff = platform.run(&["config", "diff", "-f", &emptied]);
    assert_eq!(diff.status.code(), Some(2));
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("  update      universeDocument/existing-work (content)\n")
            && report.contains("  remove      mcpServers/tracker\n"),
        "{report}"
    );
}

#[test]
fn a_universe_document_never_manages_what_a_template_owns() {
    let platform = Platform::with_platform_admin(true);
    platform.success(&[
        "config",
        "apply",
        "-f",
        &write_documents(&platform, &[("base.yaml", &base_template("required"))]),
    ]);
    let document = write_universe(
        &platform,
        "schemaVersion: 1\nkind: universe\nhandle: existing-work\nmcpServers:\n  - { serverId: warehouse, serverUrl: \"https://warehouse.example.com/mcp\", defaultServerLabel: warehouse }\n",
    );
    let before = request_count(&platform);
    let diff = platform.run(&["config", "diff", "-f", &document]);
    assert!(!diff.status.success());
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains(
            "  conflict    mcpServers/warehouse: template base manages it in this universe; leave it out of the document, or have the template drop it"
        ),
        "{report}"
    );
    let refused = platform.run(&["config", "apply", "-f", &document]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("nothing was written"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        writes_since(&platform, before)
            .iter()
            .all(|(_, _, body)| body["dryRun"] == true)
    );
}

#[test]
fn a_starter_universe_document_creates_what_is_missing_and_manages_nothing() {
    let platform = Platform::start();
    let document = write_universe(
        &platform,
        "schemaVersion: 1\nkind: universe\nhandle: existing-work\nstarter: true\nmcpServers:\n  - { serverId: tracker, serverUrl: \"https://tracker.example.com/mcp\", defaultServerLabel: tracker }\n  - { serverId: notes, serverUrl: \"https://notes.example.com/mcp\", defaultServerLabel: notes }\n",
    );
    let diff = platform.run(&["config", "diff", "-f", &document]);
    assert_eq!(diff.status.code(), Some(2));
    let report = String::from_utf8_lossy(&diff.stdout);
    assert!(
        report.contains("  create      universeDocument/existing-work: a starter")
            && report.contains("  create      mcpServers/notes\n")
            && !report.contains("mcpServers/tracker"),
        "{report}"
    );
    let before = request_count(&platform);
    platform.success(&["config", "apply", "-f", &document]);
    let writes: Vec<_> = writes_since(&platform, before)
        .into_iter()
        .filter(|(_, _, body)| body["dryRun"] != true)
        .collect();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0].2["starter"], true);
    assert_eq!(writes[0].2["stage"], "rest");
    // Nothing is managed, and the export says the document is a starter.
    let read = platform.success(&["--universe", "existing-work", "config", "export"]);
    let exported: Value = serde_yaml::from_str(&read).unwrap();
    assert_eq!(exported["starter"], true, "{read}");
}

/// The paths of every request since `from`, with their methods.
fn requests_since(platform: &Platform, from: usize) -> Vec<(String, String)> {
    platform
        .requests
        .lock()
        .unwrap()
        .iter()
        .skip(from)
        .map(|(method, path, _)| (method.clone(), path.clone()))
        .collect()
}

#[test]
fn a_templates_workspace_files_go_to_the_template_store_before_the_template() {
    let platform = Platform::with_platform_admin(true);
    let documents = write_documents(
        &platform,
        &[(
            "template.yaml",
            "schemaVersion: 1\nkind: template\nhandle: kit\nappliesTo:\n  - { scope: deployment, mode: required }\nworkspaces:\n  - workspaceId: kit\n    contents: managed\n    files:\n      - { path: skills/review, from: skills/review }\n      - { path: README.md, content: Kit. }\n",
        )],
    );
    let skill = std::path::Path::new(&documents).join("skills/review");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "# Review\n").unwrap();

    // A diff reads the files and sends nothing to the store.
    let diff = platform.run(&["config", "diff", "-f", &documents]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    assert!(
        requests_since(&platform, 0)
            .iter()
            .all(|(_, path)| !path.contains("_template-store")),
        "{:?}",
        requests_since(&platform, 0)
    );

    // Applied: the files go to the store, then the template names them.
    let before = request_count(&platform);
    platform.success(&["config", "apply", "-f", &documents]);
    let requests = requests_since(&platform, before);
    let store = |suffix: &str| format!("/api/v1/universes/_template-store/{suffix}");
    let position = |method: &str, path: &str| {
        requests
            .iter()
            .position(|(m, p)| m == method && p.starts_with(path))
            .unwrap_or_else(|| panic!("no {method} {path} in {requests:?}"))
    };
    let presence = position("GET", &store("blobs/presence"));
    let uploaded = position("POST", &store("blobs/batch"));
    let committed = position("POST", &store("vfs/snapshots"));
    let put = requests
        .iter()
        .rposition(|(method, path)| method == "PUT" && path == "/api/v1/platform/templates/kit")
        .unwrap();
    assert!(
        presence < uploaded && uploaded < committed && committed < put,
        "{requests:?}"
    );
    let writes = writes_since(&platform, before);
    let stored = writes
        .iter()
        .rfind(|(_, path, body)| path == "/api/v1/platform/templates/kit" && body["dryRun"] != true)
        .unwrap();
    let workspace = &stored.2["content"]["workspaces"][0];
    assert_eq!(workspace["contents"], "managed");
    assert!(workspace.get("files").is_none(), "{workspace}");
    assert!(
        workspace["snapshotRef"]
            .as_str()
            .is_some_and(|reference| reference.starts_with("sha256:")),
        "{workspace}"
    );

    // Applied again: unchanged, and nothing is uploaded or sent.
    let before = request_count(&platform);
    platform.success(&["config", "apply", "-f", &documents]);
    assert!(
        writes_since(&platform, before)
            .iter()
            .all(|(_, _, body)| body["dryRun"] == true)
    );
}

#[test]
fn a_universe_documents_workspace_files_load_straight_into_the_universe() {
    let platform = Platform::start();
    let document = write_universe(
        &platform,
        "schemaVersion: 1\nkind: universe\nhandle: existing-work\nworkspaces:\n  - workspaceId: docs\n    contents: managed\n    files:\n      - { path: guide.md, from: guide.md }\n",
    );
    std::fs::write(platform.directory.path().join("guide.md"), "Guide\n").unwrap();

    let diff = platform.run(&["config", "diff", "-f", &document]);
    assert_eq!(
        diff.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    assert!(
        requests_since(&platform, 0)
            .iter()
            .all(|(method, path)| method == "GET" || !path.contains("/vfs/snapshots")),
        "a diff commits nothing"
    );

    let before = request_count(&platform);
    platform.success(&["config", "apply", "-f", &document]);
    let writes = writes_since(&platform, before);
    let committed = writes
        .iter()
        .position(|(method, path, _)| method == "POST" && path.ends_with("/vfs/snapshots"))
        .unwrap_or_else(|| panic!("no commit in {writes:?}"));
    assert!(
        !writes[committed].1.contains("_template-store"),
        "a universe document's files go to the universe: {writes:?}"
    );
    let put = writes
        .iter()
        .rposition(|(_, path, body)| path.ends_with("/document") && body["dryRun"] != true)
        .unwrap();
    assert!(committed < put, "{writes:?}");
    assert_eq!(writes[put].2["stage"], "rest");
    assert!(
        writes[put].2["content"]["workspaces"][0]["snapshotRef"]
            .as_str()
            .is_some_and(|reference| reference.starts_with("sha256:")),
        "{writes:?}"
    );
}
