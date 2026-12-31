//! Model facts, how layers merge them, and the result of resolving one model.

use crate::format::{
    InputType, LimitFacts, ModelEntry, Pricing, ReleaseDate, SettingDefaults, Visibility,
};
use crate::policy::{ModelRefusal, ModelUse, ProviderPolicyOutcome, RefusalCause};
use serde::{Serialize, Serializer};
use std::collections::BTreeSet;

/// The layer a fact came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FactSource {
    /// The data compiled into the runtime.
    BuiltIn,
    /// What the provider's model list reported.
    Provider,
    /// A deployment catalog file.
    Deployment,
}

impl FactSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BuiltIn => "builtIn",
            Self::Provider => "provider",
            Self::Deployment => "deployment",
        }
    }
}

/// One unit layers override: a later layer that sets any part of a slot
/// replaces all of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum FactSlot {
    Name,
    Released,
    /// `limits.input` and `limits.context`.
    InputLimit,
    OutputLimit,
    Input,
    Tools,
    ParallelToolCalls,
    ReasoningEfforts,
    ApiKinds,
    InputPrice,
    OutputPrice,
    CacheReadPrice,
    CacheWritePrice,
    /// `visibility` and `reason`.
    Visibility,
    DefaultReasoningEffort,
    DefaultMaxOutputTokens,
    DefaultCompaction,
}

impl FactSlot {
    /// The catalog file key paths the slot covers.
    pub(crate) fn paths(self) -> &'static [&'static str] {
        match self {
            Self::Name => &["name"],
            Self::Released => &["released"],
            Self::InputLimit => &["limits.input", "limits.context"],
            Self::OutputLimit => &["limits.output"],
            Self::Input => &["input"],
            Self::Tools => &["tools"],
            Self::ParallelToolCalls => &["parallelToolCalls"],
            Self::ReasoningEfforts => &["reasoningEfforts"],
            Self::ApiKinds => &["apiKinds"],
            Self::InputPrice => &["pricing.input"],
            Self::OutputPrice => &["pricing.output"],
            Self::CacheReadPrice => &["pricing.cacheRead"],
            Self::CacheWritePrice => &["pricing.cacheWrite"],
            Self::Visibility => &["visibility", "reason"],
            Self::DefaultReasoningEffort => &["defaults.reasoningEffort"],
            Self::DefaultMaxOutputTokens => &["defaults.maxOutputTokens"],
            Self::DefaultCompaction => &["defaults.compaction"],
        }
    }
}

/// What is known about one model. `None` is unknown, never a guess.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelFacts {
    pub name: Option<String>,
    pub released: Option<ReleaseDate>,
    pub limits: LimitFacts,
    pub input: Option<BTreeSet<InputType>>,
    pub tools: Option<bool>,
    pub parallel_tool_calls: Option<bool>,
    pub reasoning_efforts: Option<Vec<String>>,
    pub api_kinds: Option<Vec<String>>,
    pub pricing: Pricing,
    /// The visibility and the reason given with it; they are set together.
    pub visibility: Option<(Visibility, Option<String>)>,
    pub defaults: SettingDefaults,
}

/// Written as a catalog file entry: the same keys, unknown facts left out.
impl Serialize for ModelFacts {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_entry().serialize(serializer)
    }
}

impl ModelFacts {
    pub fn from_entry(entry: &ModelEntry) -> Self {
        Self {
            name: entry.name.clone(),
            released: entry.released,
            limits: entry.limits.unwrap_or_default(),
            input: entry
                .input
                .as_ref()
                .map(|types| types.iter().copied().collect()),
            tools: entry.tools,
            parallel_tool_calls: entry.parallel_tool_calls,
            reasoning_efforts: entry.reasoning_efforts.clone(),
            api_kinds: entry.api_kinds.clone(),
            pricing: entry.pricing.clone().unwrap_or_default(),
            visibility: entry
                .visibility
                .map(|visibility| (visibility, entry.reason.clone())),
            defaults: entry.defaults.clone().unwrap_or_default(),
        }
    }

    /// Applies a later layer: it overrides only the fields it sets. Lists
    /// replace whole. `limits.input` and `limits.context` are one slot, so a
    /// later total window is not shadowed by an earlier input limit; prices
    /// and setting defaults merge per field, `defaults.compaction` whole.
    pub fn overlay(&mut self, later: &ModelFacts) {
        self.overlay_noting(later, |_| {});
    }

    /// [`overlay`](Self::overlay), calling `note` with each slot the later
    /// layer sets.
    pub(crate) fn overlay_noting(&mut self, later: &ModelFacts, mut note: impl FnMut(FactSlot)) {
        fn set<T: Clone>(
            slot: &mut Option<T>,
            later: &Option<T>,
            which: FactSlot,
            note: &mut impl FnMut(FactSlot),
        ) {
            if later.is_some() {
                slot.clone_from(later);
                note(which);
            }
        }
        let note = &mut note;
        set(&mut self.name, &later.name, FactSlot::Name, note);
        set(
            &mut self.released,
            &later.released,
            FactSlot::Released,
            note,
        );
        if later.limits.input.is_some() || later.limits.context.is_some() {
            self.limits.input = later.limits.input;
            self.limits.context = later.limits.context;
            note(FactSlot::InputLimit);
        }
        set(
            &mut self.limits.output,
            &later.limits.output,
            FactSlot::OutputLimit,
            note,
        );
        set(&mut self.input, &later.input, FactSlot::Input, note);
        set(&mut self.tools, &later.tools, FactSlot::Tools, note);
        set(
            &mut self.parallel_tool_calls,
            &later.parallel_tool_calls,
            FactSlot::ParallelToolCalls,
            note,
        );
        set(
            &mut self.reasoning_efforts,
            &later.reasoning_efforts,
            FactSlot::ReasoningEfforts,
            note,
        );
        set(
            &mut self.api_kinds,
            &later.api_kinds,
            FactSlot::ApiKinds,
            note,
        );
        set(
            &mut self.pricing.input,
            &later.pricing.input,
            FactSlot::InputPrice,
            note,
        );
        set(
            &mut self.pricing.output,
            &later.pricing.output,
            FactSlot::OutputPrice,
            note,
        );
        set(
            &mut self.pricing.cache_read,
            &later.pricing.cache_read,
            FactSlot::CacheReadPrice,
            note,
        );
        set(
            &mut self.pricing.cache_write,
            &later.pricing.cache_write,
            FactSlot::CacheWritePrice,
            note,
        );
        set(
            &mut self.visibility,
            &later.visibility,
            FactSlot::Visibility,
            note,
        );
        set(
            &mut self.defaults.reasoning_effort,
            &later.defaults.reasoning_effort,
            FactSlot::DefaultReasoningEffort,
            note,
        );
        set(
            &mut self.defaults.max_output_tokens,
            &later.defaults.max_output_tokens,
            FactSlot::DefaultMaxOutputTokens,
            note,
        );
        set(
            &mut self.defaults.compaction,
            &later.defaults.compaction,
            FactSlot::DefaultCompaction,
            note,
        );
    }

    /// The facts as a catalog file entry would write them, without `match`.
    pub fn to_entry(&self) -> ModelEntry {
        let (visibility, reason) = match &self.visibility {
            Some((visibility, reason)) => (Some(*visibility), reason.clone()),
            None => (None, None),
        };
        ModelEntry {
            match_: Vec::new(),
            name: self.name.clone(),
            released: self.released,
            limits: (!self.limits.is_empty()).then_some(self.limits),
            input: self
                .input
                .as_ref()
                .map(|types| types.iter().copied().collect()),
            tools: self.tools,
            parallel_tool_calls: self.parallel_tool_calls,
            reasoning_efforts: self.reasoning_efforts.clone(),
            api_kinds: self.api_kinds.clone(),
            pricing: (!self.pricing.is_empty()).then(|| self.pricing.clone()),
            visibility,
            reason,
            defaults: (!self.defaults.is_empty()).then(|| self.defaults.clone()),
        }
    }

    /// Whether the fact at a catalog file key path (`limits.output`,
    /// `pricing.cacheRead`, `reason`) is known. Unknown paths are not.
    pub(crate) fn has_field(&self, path: &str) -> bool {
        match path {
            "name" => self.name.is_some(),
            "released" => self.released.is_some(),
            "limits.input" => self.limits.input.is_some(),
            "limits.output" => self.limits.output.is_some(),
            "limits.context" => self.limits.context.is_some(),
            "input" => self.input.is_some(),
            "tools" => self.tools.is_some(),
            "parallelToolCalls" => self.parallel_tool_calls.is_some(),
            "reasoningEfforts" => self.reasoning_efforts.is_some(),
            "apiKinds" => self.api_kinds.is_some(),
            "pricing.input" => self.pricing.input.is_some(),
            "pricing.output" => self.pricing.output.is_some(),
            "pricing.cacheRead" => self.pricing.cache_read.is_some(),
            "pricing.cacheWrite" => self.pricing.cache_write.is_some(),
            "visibility" => self.visibility.is_some(),
            "reason" => self
                .visibility
                .as_ref()
                .is_some_and(|(_, reason)| reason.is_some()),
            "defaults.reasoningEffort" => self.defaults.reasoning_effort.is_some(),
            "defaults.maxOutputTokens" => self.defaults.max_output_tokens.is_some(),
            "defaults.compaction" => self.defaults.compaction.is_some(),
            _ => false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// The input limit: `limits.input` when known; otherwise the shared
    /// window less the output it must leave room for, capped at a quarter
    /// of the window so a large output limit cannot consume it; otherwise
    /// the window. A separate input limit is never reduced by output.
    pub fn input_limit_tokens(&self) -> Option<u32> {
        let LimitFacts {
            input,
            output,
            context,
        } = self.limits;
        let tokens = match (input, context, output) {
            (Some(input), _, _) => input,
            (None, Some(context), Some(output)) => context - output.min(context / 4),
            (None, Some(context), None) => context,
            (None, None, _) => return None,
        };
        u32::try_from(tokens).ok().filter(|tokens| *tokens > 0)
    }
}

/// The merged facts and policy for one model of one provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedModel {
    pub facts: ModelFacts,
    /// Layers that contributed at least one fact.
    pub fact_sources: BTreeSet<FactSource>,
    /// The provider's `allow` and `deny` lists applied to the model id.
    pub provider_policy: ProviderPolicyOutcome,
}

impl ResolvedModel {
    pub fn input_limit_tokens(&self) -> Option<u32> {
        self.facts.input_limit_tokens()
    }

    /// The model's API kinds among the provider's, in the provider's order.
    /// Absent `apiKinds` means every kind of the provider.
    pub fn listed_under(&self, provider_api_kinds: &[String]) -> Vec<String> {
        match &self.facts.api_kinds {
            Some(kinds) => provider_api_kinds
                .iter()
                .filter(|kind| kinds.contains(kind))
                .cloned()
                .collect(),
            None => provider_api_kinds.to_vec(),
        }
    }

    pub fn visibility(&self) -> Visibility {
        self.facts
            .visibility
            .as_ref()
            .map_or(Visibility::Shown, |(visibility, _)| *visibility)
    }

    pub fn visibility_reason(&self) -> Option<&str> {
        self.facts
            .visibility
            .as_ref()
            .and_then(|(_, reason)| reason.as_deref())
    }

    /// Hidden models are left out of pickers but can still be named.
    pub fn is_hidden(&self) -> bool {
        self.visibility() == Visibility::Hidden
    }

    /// The input types that `usage` can send this model; unknown when nothing describes
    /// what it reads.
    pub fn input_types(&self, usage: ModelUse) -> Option<BTreeSet<InputType>> {
        let known = self.facts.input.as_ref()?;
        Some(
            usage
                .input_types()
                .iter()
                .copied()
                .filter(|input| known.contains(input))
                .collect(),
        )
    }

    /// Why the model may not be put to `usage`, if it may not: `denied`,
    /// then the provider's deny list, then its allow list, then explicit lack
    /// of tool support for an agent run. Unknown tool support is assumed
    /// present; `hidden` never refuses.
    pub fn refusal(&self, usage: ModelUse) -> Option<ModelRefusal> {
        if self.visibility() == Visibility::Denied {
            return Some(ModelRefusal {
                cause: RefusalCause::Denied,
                reason: self.visibility_reason().map(str::to_owned),
            });
        }
        match &self.provider_policy {
            ProviderPolicyOutcome::InDenyList { pattern } => {
                return Some(ModelRefusal {
                    cause: RefusalCause::InDenyList {
                        pattern: pattern.clone(),
                    },
                    reason: None,
                });
            }
            ProviderPolicyOutcome::NotInAllowList => {
                return Some(ModelRefusal {
                    cause: RefusalCause::NotInAllowList,
                    reason: None,
                });
            }
            ProviderPolicyOutcome::Allowed => {}
        }
        if self.facts.tools == Some(false) && usage == ModelUse::Agent {
            return Some(ModelRefusal {
                cause: RefusalCause::NoToolSupport,
                reason: None,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(input: Option<u64>, output: Option<u64>, context: Option<u64>) -> ModelFacts {
        ModelFacts {
            limits: LimitFacts {
                input,
                output,
                context,
            },
            ..ModelFacts::default()
        }
    }

    #[test]
    fn a_later_entry_overrides_only_the_fields_it_sets() {
        let mut facts = ModelFacts {
            name: Some("Earlier".to_owned()),
            tools: Some(true),
            reasoning_efforts: Some(vec!["low".to_owned(), "high".to_owned()]),
            input: Some(BTreeSet::from([InputType::Text, InputType::Image])),
            ..limits(None, Some(1_000), Some(100_000))
        };
        facts.defaults.reasoning_effort = Some("low".to_owned());
        facts.pricing.input = Some(crate::UsdPerMillion::parse("1").unwrap());
        let mut later = ModelFacts {
            reasoning_efforts: Some(vec!["max".to_owned()]),
            ..ModelFacts::default()
        };
        later.defaults.max_output_tokens = Some(500);
        later.pricing.output = Some(crate::UsdPerMillion::parse("2").unwrap());
        facts.overlay(&later);

        assert_eq!(facts.name.as_deref(), Some("Earlier"));
        assert_eq!(facts.tools, Some(true));
        assert_eq!(facts.reasoning_efforts, Some(vec!["max".to_owned()]));
        assert_eq!(facts.limits.context, Some(100_000));
        assert_eq!(facts.limits.output, Some(1_000));
        assert_eq!(facts.defaults.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(facts.defaults.max_output_tokens, Some(500));
        assert_eq!(facts.pricing.input.as_ref().map(|p| p.as_str()), Some("1"));
        assert_eq!(facts.pricing.output.as_ref().map(|p| p.as_str()), Some("2"));
    }

    #[test]
    fn a_later_context_replaces_an_earlier_input_limit() {
        let mut facts = limits(Some(922_000), Some(128_000), Some(1_050_000));
        facts.overlay(&limits(None, None, Some(128_000)));
        assert_eq!(
            facts.limits,
            LimitFacts {
                input: None,
                output: Some(128_000),
                context: Some(128_000),
            }
        );

        let mut facts = limits(None, Some(8_000), Some(64_000));
        facts.overlay(&limits(Some(50_000), None, None));
        assert_eq!(facts.limits.context, None);
        assert_eq!(facts.input_limit_tokens(), Some(50_000));
    }

    #[test]
    fn input_limit_is_context_minus_capped_output() {
        assert_eq!(
            limits(None, Some(16_000), Some(128_000)).input_limit_tokens(),
            Some(112_000)
        );
        // An output limit above a quarter of the window reserves only the quarter.
        assert_eq!(
            limits(None, Some(384_000), Some(128_000)).input_limit_tokens(),
            Some(96_000)
        );
        assert_eq!(
            limits(None, Some(200_000), Some(200_000)).input_limit_tokens(),
            Some(150_000)
        );
        assert_eq!(
            limits(None, None, Some(32_000)).input_limit_tokens(),
            Some(32_000)
        );
        assert_eq!(limits(None, Some(4_000), None).input_limit_tokens(), None);
    }

    #[test]
    fn a_separate_input_limit_is_never_reduced_by_output() {
        assert_eq!(
            limits(Some(922_000), Some(128_000), Some(1_050_000)).input_limit_tokens(),
            Some(922_000)
        );
        assert_eq!(
            limits(Some(200_000), Some(64_000), None).input_limit_tokens(),
            Some(200_000)
        );
    }

    #[test]
    fn visibility_and_reason_replace_together() {
        let mut facts = ModelFacts {
            visibility: Some((Visibility::Denied, Some("Superseded.".to_owned()))),
            ..ModelFacts::default()
        };
        facts.overlay(&ModelFacts {
            visibility: Some((Visibility::Hidden, None)),
            ..ModelFacts::default()
        });
        assert_eq!(facts.visibility, Some((Visibility::Hidden, None)));
        facts.overlay(&ModelFacts::default());
        assert_eq!(facts.visibility, Some((Visibility::Hidden, None)));
    }

    #[test]
    fn compaction_default_replaces_whole() {
        use crate::CompactionDefault;
        let mut facts = ModelFacts::default();
        facts.defaults.compaction = Some(CompactionDefault::ProviderStandalone {
            compact_threshold_tokens: Some(100),
            target_tokens: Some(50),
        });
        let mut later = ModelFacts::default();
        later.defaults.compaction = Some(CompactionDefault::ProviderStandalone {
            compact_threshold_tokens: None,
            target_tokens: None,
        });
        facts.overlay(&later);
        assert_eq!(
            facts.defaults.compaction,
            Some(CompactionDefault::ProviderStandalone {
                compact_threshold_tokens: None,
                target_tokens: None,
            })
        );
    }
}
