//! The static catalog as one view: every file merged, with the file each
//! part came from. Operators read it to see what the built-in data and
//! their deployment files amount to.

use crate::facts::{FactSlot, ModelFacts};
use crate::{CompiledLayer, ModelPattern};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// The merged static catalog. Serializes with the catalog file's key names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSnapshot {
    /// The files, in the order they apply: built-in, then deployment files.
    pub sources: Vec<SnapshotSource>,
    /// Providers with an allow or deny list, by lowercase provider id.
    pub providers: Vec<ProviderPolicySnapshot>,
    /// Entries merged by key across files: general entries first, then each
    /// provider's, by lowercase provider id, then by lowercase key.
    pub models: Vec<EntrySnapshot>,
}

/// One catalog file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotSource {
    /// The built-in file's name, or the deployment file's path.
    pub name: String,
    pub kind: SourceKind,
    /// The models.dev revision a generated built-in file was made from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceKind {
    /// Compiled into the runtime.
    BuiltIn,
    /// Named by the deployment.
    Deployment,
}

/// A provider's allow and deny lists; a later file replaces a list whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPolicySnapshot {
    pub provider_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow: Option<SourcedPatterns>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny: Option<SourcedPatterns>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcedPatterns {
    pub patterns: Vec<String>,
    pub source: String,
}

/// One key of a `models` mapping, merged across the files that write it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntrySnapshot {
    /// The provider section the entry is in; absent for the general `models`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// As the last file that wrote it spells it.
    pub key: String,
    /// The `match` patterns of every file's entry under this key, each with
    /// the first file that listed it. A file's facts apply to the key and
    /// to the patterns that file lists.
    #[serde(rename = "match", skip_serializing_if = "Vec::is_empty")]
    pub match_: Vec<SourcedPattern>,
    /// The facts after every file applied, field by field as layers merge.
    pub facts: ModelFacts,
    /// For each known fact, by catalog file key path (`limits.output`,
    /// `pricing.cacheRead`), the file that set it.
    pub field_sources: BTreeMap<&'static str, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcedPattern {
    pub pattern: String,
    pub source: String,
}

/// One model's facts from the static layers, with the entry that set each.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplainedModel {
    pub facts: ModelFacts,
    /// By catalog file key path, as [`EntrySnapshot::field_sources`].
    pub field_sources: BTreeMap<&'static str, FieldOrigin>,
}

/// The entry that set a fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldOrigin {
    pub source: String,
    /// The provider section of the entry; absent for the general `models`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub key: String,
}

/// The origin of each slot, spread over the key paths of the slot that
/// have a value.
pub(crate) fn field_map<T: Clone>(
    facts: &ModelFacts,
    origins: BTreeMap<FactSlot, T>,
) -> BTreeMap<&'static str, T> {
    origins
        .into_iter()
        .flat_map(|(slot, origin)| {
            slot.paths()
                .iter()
                .filter(|path| facts.has_field(path))
                .map(move |path| (*path, origin.clone()))
        })
        .collect()
}

#[derive(Default)]
struct MergedEntry {
    key: String,
    facts: ModelFacts,
    /// Slot → index of the layer that last set it.
    slots: BTreeMap<FactSlot, usize>,
    patterns: Vec<(String, usize)>,
    seen: BTreeSet<String>,
}

impl MergedEntry {
    fn apply(&mut self, key: &str, entry: &crate::ModelEntry, layer: usize) {
        key.clone_into(&mut self.key);
        self.facts
            .overlay_noting(&ModelFacts::from_entry(entry), |slot| {
                self.slots.insert(slot, layer);
            });
        for pattern in &entry.match_ {
            if self.seen.insert(pattern.lower().to_owned()) {
                self.patterns.push((pattern.as_str().to_owned(), layer));
            }
        }
    }
}

#[derive(Default)]
struct MergedPolicy {
    allow: Option<(Vec<String>, usize)>,
    deny: Option<(Vec<String>, usize)>,
}

pub(crate) fn build<'a>(layers: impl Iterator<Item = &'a CompiledLayer>) -> CatalogSnapshot {
    let layers: Vec<&CompiledLayer> = layers.collect();
    let name = |index: usize| layers[index].name.clone();
    let mut entries: BTreeMap<(Option<String>, String), MergedEntry> = BTreeMap::new();
    let mut policies: BTreeMap<String, MergedPolicy> = BTreeMap::new();
    for (index, layer) in layers.iter().enumerate() {
        let file = &layer.file;
        for (key, entry) in &file.models {
            entries
                .entry((None, crate::pattern::model_key(key)))
                .or_default()
                .apply(key, &entry.0, index);
        }
        for (provider, section) in &file.providers {
            let provider = provider.to_ascii_lowercase();
            for (key, entry) in &section.models {
                entries
                    .entry((Some(provider.clone()), crate::pattern::model_key(key)))
                    .or_default()
                    .apply(key, entry, index);
            }
        }
        // As the catalog applies them: only deployment files set policy.
        if layer.kind != SourceKind::Deployment {
            continue;
        }
        let patterns =
            |list: &[ModelPattern]| list.iter().map(|item| item.as_str().to_owned()).collect();
        for (provider, section) in &file.providers {
            let policy = policies.entry(provider.to_ascii_lowercase()).or_default();
            if let Some(allow) = &section.allow {
                policy.allow = Some((patterns(allow), index));
            }
            if let Some(deny) = &section.deny {
                policy.deny = Some((patterns(deny), index));
            }
        }
    }
    let sourced = |list: Option<(Vec<String>, usize)>| {
        list.map(|(patterns, index)| SourcedPatterns {
            patterns,
            source: name(index),
        })
    };
    CatalogSnapshot {
        sources: layers
            .iter()
            .map(|layer| SnapshotSource {
                name: layer.name.clone(),
                kind: layer.kind,
                revision: layer.revision.clone(),
            })
            .collect(),
        providers: policies
            .into_iter()
            .filter(|(_, policy)| policy.allow.is_some() || policy.deny.is_some())
            .map(|(provider_id, policy)| ProviderPolicySnapshot {
                provider_id,
                allow: sourced(policy.allow),
                deny: sourced(policy.deny),
            })
            .collect(),
        models: entries
            .into_iter()
            .map(|((provider_id, _), merged)| {
                let origins: BTreeMap<FactSlot, String> = merged
                    .slots
                    .into_iter()
                    .map(|(slot, index)| (slot, name(index)))
                    .collect();
                EntrySnapshot {
                    provider_id,
                    key: merged.key,
                    match_: merged
                        .patterns
                        .into_iter()
                        .map(|(pattern, index)| SourcedPattern {
                            pattern,
                            source: name(index),
                        })
                        .collect(),
                    field_sources: field_map(&merged.facts, origins),
                    facts: merged.facts,
                }
            })
            .collect(),
    }
}
