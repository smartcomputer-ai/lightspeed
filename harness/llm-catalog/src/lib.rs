//! The model catalog: facts and policy for the models providers list.
//!
//! Facts merge field by field in layers, the later winning: the built-in
//! data, then what the provider reported, then each deployment file in the
//! order given. Within a layer, general `models` entries apply before
//! `providers.<id>.models` entries, and globs before snapshot or vendor-prefix
//! matches before the exact id. The catalog never adds models; which models
//! exist is what the provider lists.
//!
//! This crate does no I/O. The runtime reads deployment files and passes their
//! text in.

mod builtin;
mod error;
mod facts;
mod format;
mod pattern;
mod policy;
mod snapshot;

pub use builtin::BUILTIN_SOURCES;
pub use error::CatalogError;
pub use facts::{FactSource, ModelFacts, ResolvedModel};
pub use format::{
    AGENT_API_KINDS, CATALOG_VERSION, CatalogFile, CatalogVersion, CompactionDefault,
    GeneralModelEntry, InputType, LimitFacts, ModelEntry, Pricing, ProviderSection, ReleaseDate,
    SettingDefaults, TRANSCRIPTION_API_KIND, UsdPerMillion, Visibility,
};
pub use pattern::{MatchTier, ModelPattern};
pub use policy::{ModelRefusal, ModelUse, ProviderPolicyOutcome, RefusalCause};
pub use snapshot::{
    CatalogSnapshot, EntrySnapshot, ExplainedModel, FieldOrigin, ProviderPolicySnapshot,
    SnapshotSource, SourceKind, SourcedPattern, SourcedPatterns,
};

use facts::FactSlot;
use pattern::literal_candidates;
use policy::ProviderPolicy;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};

/// A catalog file's text and the name errors should give it (its path).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogSource<'a> {
    pub name: &'a str,
    pub text: &'a str,
}

/// Built-in data plus deployment files, compiled for lookups.
#[derive(Debug)]
pub struct ModelCatalog {
    builtin: Arc<[CompiledLayer]>,
    deployment: Vec<CompiledLayer>,
    deployment_files: Vec<String>,
    /// By lowercase provider id.
    policies: HashMap<String, ProviderPolicy>,
}

impl ModelCatalog {
    /// The built-in data alone, parsed once.
    ///
    /// # Panics
    ///
    /// If the shipped data is invalid; a unit test guards against that.
    pub fn builtin() -> Arc<ModelCatalog> {
        static BUILTIN: OnceLock<Arc<ModelCatalog>> = OnceLock::new();
        BUILTIN
            .get_or_init(|| {
                let layers = BUILTIN_SOURCES
                    .iter()
                    .map(|source| {
                        let file = Self::parse_file(*source).unwrap_or_else(|error| {
                            panic!("built-in model catalog is invalid: {error}")
                        });
                        CompiledLayer::compile(*source, SourceKind::BuiltIn, file)
                    })
                    .collect::<Vec<_>>();
                Arc::new(ModelCatalog {
                    builtin: layers.into(),
                    deployment: Vec::new(),
                    deployment_files: Vec::new(),
                    policies: HashMap::new(),
                })
            })
            .clone()
    }

    /// The built-in data plus deployment files, applied in the order given.
    pub fn with_deployment_files(
        sources: &[CatalogSource<'_>],
    ) -> Result<ModelCatalog, CatalogError> {
        let builtin = Self::builtin();
        let mut catalog = ModelCatalog {
            builtin: builtin.builtin.clone(),
            deployment: Vec::with_capacity(sources.len()),
            deployment_files: Vec::with_capacity(sources.len()),
            policies: builtin.policies.clone(),
        };
        for source in sources {
            let file = Self::parse_file(*source)?;
            for (provider, section) in &file.providers {
                let policy = catalog
                    .policies
                    .entry(provider.to_ascii_lowercase())
                    .or_default();
                if section.allow.is_some() {
                    policy.allow.clone_from(&section.allow);
                }
                if section.deny.is_some() {
                    policy.deny.clone_from(&section.deny);
                }
            }
            catalog.deployment.push(CompiledLayer::compile(
                *source,
                SourceKind::Deployment,
                file,
            ));
            catalog.deployment_files.push(source.name.to_owned());
        }
        Ok(catalog)
    }

    /// Parses and validates one file without applying it.
    pub fn parse_file(source: CatalogSource<'_>) -> Result<CatalogFile, CatalogError> {
        let file: CatalogFile = serde_yaml::from_str(source.text)
            .map_err(|error| CatalogError::from_yaml(source.name, &error))?;
        format::validate(source.name, &file)?;
        Ok(file)
    }

    /// The deployment files applied, in order.
    pub fn deployment_files(&self) -> &[String] {
        &self.deployment_files
    }

    /// Every layer applied to one model of one provider: built-in, then
    /// `reported` (the provider's own facts, when known), then each
    /// deployment file. Provider and model ids compare without ASCII case.
    /// With `reported` absent this is the static view gateway checks use.
    pub fn resolve(
        &self,
        provider_id: &str,
        model_id: &str,
        reported: Option<&ModelFacts>,
    ) -> ResolvedModel {
        let provider = provider_id.to_ascii_lowercase();
        let model = pattern::model_key(model_id);
        let mut facts = ModelFacts::default();
        let mut fact_sources = BTreeSet::new();
        for layer in self.builtin.iter() {
            if layer.apply(&provider, &model, &mut facts) {
                fact_sources.insert(FactSource::BuiltIn);
            }
        }
        if let Some(reported) = reported.filter(|reported| !reported.is_empty()) {
            facts.overlay(reported);
            fact_sources.insert(FactSource::Provider);
        }
        for layer in &self.deployment {
            if layer.apply(&provider, &model, &mut facts) {
                fact_sources.insert(FactSource::Deployment);
            }
        }
        let provider_policy = self
            .policies
            .get(&provider)
            .map_or(ProviderPolicyOutcome::Allowed, |policy| {
                policy.outcome(&model)
            });
        ResolvedModel {
            facts,
            fact_sources,
            provider_policy,
        }
    }

    /// The static layers (built-in, then each deployment file) applied to
    /// one model of one provider, with the entry that set each fact. What
    /// the provider reports is not included.
    pub fn explain(&self, provider_id: &str, model_id: &str) -> ExplainedModel {
        let provider = provider_id.to_ascii_lowercase();
        let model = pattern::model_key(model_id);
        let mut facts = ModelFacts::default();
        let mut origins: BTreeMap<FactSlot, FieldOrigin> = BTreeMap::new();
        for layer in self.layers() {
            layer.apply_noting(&provider, &model, &mut facts, |slot, scope, key| {
                origins.insert(
                    slot,
                    FieldOrigin {
                        source: layer.name.clone(),
                        provider_id: scope.map(str::to_owned),
                        key: key.to_owned(),
                    },
                );
            });
        }
        let field_sources = snapshot::field_map(&facts, origins);
        ExplainedModel {
            facts,
            field_sources,
        }
    }

    /// Every file applied, built-in first, merged into one view with the
    /// file each part came from. It reads only the catalog files: which
    /// models a provider lists, and what it reports about them, are not in it.
    pub fn snapshot(&self) -> CatalogSnapshot {
        snapshot::build(self.layers())
    }

    fn layers(&self) -> impl Iterator<Item = &CompiledLayer> {
        self.builtin.iter().chain(&self.deployment)
    }
}

/// One file's entries, indexed for lookups, and the file itself.
#[derive(Debug)]
struct CompiledLayer {
    name: String,
    kind: SourceKind,
    /// The models.dev revision a generated built-in file was made from.
    revision: Option<String>,
    file: CatalogFile,
    general: CompiledSection,
    /// By lowercase provider id.
    providers: HashMap<String, CompiledSection>,
}

impl CompiledLayer {
    fn compile(source: CatalogSource<'_>, kind: SourceKind, file: CatalogFile) -> Self {
        let general = CompiledSection::compile(
            file.models
                .iter()
                .map(|(key, entry)| (key.as_str(), &entry.0)),
        );
        let providers = file
            .providers
            .iter()
            .map(|(provider, section)| {
                (
                    provider.to_ascii_lowercase(),
                    CompiledSection::compile(
                        section
                            .models
                            .iter()
                            .map(|(key, entry)| (key.as_str(), entry)),
                    ),
                )
            })
            .collect();
        Self {
            name: source.name.to_owned(),
            kind,
            revision: match kind {
                SourceKind::BuiltIn => builtin::source_revision(source.text),
                SourceKind::Deployment => None,
            },
            file,
            general,
            providers,
        }
    }

    /// Applies matching entries onto `facts`; reports whether any of them
    /// set a fact.
    fn apply(&self, provider: &str, model: &str, facts: &mut ModelFacts) -> bool {
        self.apply_noting(provider, model, facts, |_, _, _| {})
    }

    /// [`apply`](Self::apply), calling `note` with each slot set, the
    /// provider section it came from (`None` for the general `models`) and
    /// the entry key.
    fn apply_noting(
        &self,
        provider: &str,
        model: &str,
        facts: &mut ModelFacts,
        mut note: impl FnMut(FactSlot, Option<&str>, &str),
    ) -> bool {
        let mut contributed = false;
        let sections = std::iter::once((None, &self.general)).chain(
            self.providers
                .get(provider)
                .map(|section| (Some(provider), section)),
        );
        for (scope, section) in sections {
            for (key, entry) in section.matches(model) {
                if !entry.is_empty() {
                    facts.overlay_noting(entry, |slot| note(slot, scope, key));
                    contributed = true;
                }
            }
        }
        contributed
    }
}

/// Entries of one `models` mapping.
#[derive(Debug, Default)]
struct CompiledSection {
    /// Entry keys and facts, in key byte order.
    entries: Vec<(String, ModelFacts)>,
    /// Lowercase literal key or `match` item → (entry, literal characters).
    literals: HashMap<String, Vec<(usize, usize)>>,
    /// Glob keys and `match` items → entry.
    globs: Vec<(ModelPattern, usize)>,
}

impl CompiledSection {
    fn compile<'a>(entries: impl Iterator<Item = (&'a str, &'a ModelEntry)>) -> Self {
        let mut section = CompiledSection::default();
        for (index, (key, entry)) in entries.enumerate() {
            let key_pattern = ModelPattern::parse(key)
                .unwrap_or_else(|error| unreachable!("keys are validated when parsed: {error}"));
            for pattern in std::iter::once(&key_pattern).chain(&entry.match_) {
                if pattern.is_glob() {
                    section.globs.push((pattern.clone(), index));
                } else {
                    section
                        .literals
                        .entry(pattern.lower().to_owned())
                        .or_default()
                        .push((index, pattern.literal_chars()));
                }
            }
            section
                .entries
                .push((key.to_owned(), ModelFacts::from_entry(entry)));
        }
        section
    }

    /// The facts of every entry matching a lowercase id, in the order they
    /// apply: globs (fewer literal characters first), then snapshot and
    /// vendor-prefix matches, then the exact id; ties by key byte order.
    fn matches(&self, model: &str) -> Vec<(&str, &ModelFacts)> {
        let mut best: HashMap<usize, (MatchTier, usize)> = HashMap::new();
        let mut note = |index: usize, rank: (MatchTier, usize)| {
            best.entry(index)
                .and_modify(|current| *current = (*current).max(rank))
                .or_insert(rank);
        };
        for (candidate, tier) in literal_candidates(model) {
            for (index, chars) in self.literals.get(candidate).into_iter().flatten() {
                note(*index, (tier, *chars));
            }
        }
        for (pattern, index) in &self.globs {
            if let Some(tier) = pattern.match_lower(model) {
                note(*index, (tier, pattern.literal_chars()));
            }
        }
        let mut ordered: Vec<_> = best.into_iter().collect();
        ordered.sort_by(|(left, left_rank), (right, right_rank)| {
            left_rank.cmp(right_rank).then_with(|| {
                self.entries[*left]
                    .0
                    .as_bytes()
                    .cmp(self.entries[*right].0.as_bytes())
            })
        });
        ordered
            .into_iter()
            .map(|(index, _)| {
                let (key, facts) = &self.entries[index];
                (key.as_str(), facts)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
