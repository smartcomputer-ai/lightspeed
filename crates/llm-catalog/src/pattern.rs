//! Model id patterns: a key or `match` item, and the tier it matches an id at.

use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};
use std::fmt;

/// Longest pattern accepted, in bytes; the same bound model ids have on the wire.
const MAX_PATTERN_BYTES: usize = 512;

/// How closely a pattern matches a model id. Later tiers win when several
/// entries match the same id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MatchTier {
    /// The pattern contains `*`.
    Glob,
    /// The id is the pattern plus a date snapshot suffix, behind at most one
    /// vendor prefix, or the pattern behind one vendor prefix.
    Variant,
    /// The id is the pattern.
    Exact,
}

/// A model key or `match` item. Matching ignores ASCII case, and a dot
/// between two digits matches a dash (see [`model_key`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ModelPattern {
    raw: String,
    lower: String,
    glob: bool,
}

impl ModelPattern {
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("a model pattern must not be empty".to_owned());
        }
        if raw.trim() != raw {
            return Err(format!(
                "model pattern {raw:?} must not have surrounding whitespace"
            ));
        }
        if raw.len() > MAX_PATTERN_BYTES {
            return Err(format!(
                "model pattern is {} bytes; at most {MAX_PATTERN_BYTES} are allowed",
                raw.len()
            ));
        }
        if raw.chars().any(char::is_control) {
            return Err(format!(
                "model pattern {raw:?} must not contain control characters"
            ));
        }
        if raw.contains("**") {
            return Err(format!(
                "model pattern {raw:?} contains `**`; a single `*` already matches any run of characters"
            ));
        }
        Ok(Self {
            raw: raw.to_owned(),
            lower: model_key(raw),
            glob: raw.contains('*'),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn is_glob(&self) -> bool {
        self.glob
    }

    /// Characters other than `*`; ranks globs (fewer first) and breaks ties
    /// between other matches of one tier (shorter first).
    pub fn literal_chars(&self) -> usize {
        self.lower.chars().filter(|ch| *ch != '*').count()
    }

    pub(crate) fn lower(&self) -> &str {
        &self.lower
    }

    /// The tier at which this pattern matches `model_id`, if it does.
    pub fn match_tier(&self, model_id: &str) -> Option<MatchTier> {
        self.match_lower(&model_key(model_id))
    }

    pub(crate) fn match_lower(&self, id: &str) -> Option<MatchTier> {
        if self.glob {
            let matched = glob_matches(&self.lower, id)
                || strip_vendor(id).is_some_and(|rest| glob_matches(&self.lower, rest));
            return matched.then_some(MatchTier::Glob);
        }
        literal_candidates(id)
            .into_iter()
            .filter(|(candidate, _)| *candidate == self.lower)
            .map(|(_, tier)| tier)
            .max()
    }
}

impl fmt::Display for ModelPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// As written.
impl Serialize for ModelPattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for ModelPattern {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(PatternVisitor)
    }
}

struct PatternVisitor;

impl Visitor<'_> for PatternVisitor {
    type Value = ModelPattern;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a model id or a glob with `*`")
    }

    fn visit_str<E>(self, value: &str) -> Result<ModelPattern, E>
    where
        E: de::Error,
    {
        ModelPattern::parse(value).map_err(E::custom)
    }
}

/// The form ids and patterns are compared in: lowercase, with a dot between
/// two digits written as a dash. Providers write versions both ways
/// (Anthropic's `claude-opus-5-5`, OpenRouter's `anthropic/claude-opus-5.5`),
/// and no id distinguishes a model by that choice alone.
pub(crate) fn model_key(id: &str) -> String {
    let bytes = id.as_bytes();
    id.char_indices()
        .map(|(index, ch)| {
            let between_digits = ch == '.'
                && index > 0
                && bytes[index - 1].is_ascii_digit()
                && bytes.get(index + 1).is_some_and(u8::is_ascii_digit);
            if between_digits {
                '-'
            } else {
                ch.to_ascii_lowercase()
            }
        })
        .collect()
}

/// The literal keys a normalized id can be found under, with the tier each
/// gives: the id itself, then without its snapshot suffix, its vendor prefix,
/// or both.
pub(crate) fn literal_candidates(id: &str) -> Vec<(&str, MatchTier)> {
    let mut candidates = vec![(id, MatchTier::Exact)];
    if let Some(base) = strip_snapshot(id) {
        candidates.push((base, MatchTier::Variant));
    }
    if let Some(rest) = strip_vendor(id) {
        candidates.push((rest, MatchTier::Variant));
        if let Some(base) = strip_snapshot(rest) {
            candidates.push((base, MatchTier::Variant));
        }
    }
    candidates
}

/// `id` without a trailing `-YYYY-MM-DD` or `-YYYYMMDD` snapshot suffix.
pub(crate) fn strip_snapshot(id: &str) -> Option<&str> {
    let dashed = id.len().checked_sub(11).and_then(|start| {
        let (base, suffix) = id.split_at_checked(start)?;
        let date = suffix.strip_prefix('-')?;
        let shaped = date.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        });
        shaped.then_some(base)
    });
    let compact = || {
        let start = id.len().checked_sub(9)?;
        let (base, suffix) = id.split_at_checked(start)?;
        let date = suffix.strip_prefix('-')?;
        date.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then_some(base)
    };
    dashed.or_else(compact).filter(|base| !base.is_empty())
}

/// `id` behind one vendor prefix (`deepseek/deepseek-v4-pro` →
/// `deepseek-v4-pro`).
pub(crate) fn strip_vendor(id: &str) -> Option<&str> {
    let (vendor, rest) = id.split_once('/')?;
    (!vendor.is_empty() && !rest.is_empty()).then_some(rest)
}

/// Whether `text` matches `pattern`, where `*` matches any run of characters,
/// including none and including `/`.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let (mut p, mut t) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            backtrack = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((star, matched)) = backtrack {
            p = star + 1;
            t = matched + 1;
            backtrack = Some((star, matched + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|byte| *byte == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(raw: &str) -> ModelPattern {
        ModelPattern::parse(raw).expect("valid pattern")
    }

    #[test]
    fn exact_key_matches_only_its_id() {
        let key = pattern("gpt-5");
        assert_eq!(key.match_tier("gpt-5"), Some(MatchTier::Exact));
        for id in ["gpt-5-mini", "gpt-5.1", "gpt-", "xgpt-5", "gpt-5-latest"] {
            assert_eq!(key.match_tier(id), None, "{id}");
        }
    }

    #[test]
    fn date_snapshot_suffix_matches_dashed_and_compact_forms() {
        let key = pattern("gpt-5");
        assert_eq!(key.match_tier("gpt-5-2025-08-07"), Some(MatchTier::Variant));
        assert_eq!(
            pattern("claude-opus-4-5").match_tier("claude-opus-4-5-20251101"),
            Some(MatchTier::Variant)
        );
    }

    #[test]
    fn snapshot_suffix_requires_a_full_date() {
        let key = pattern("gpt-5");
        for id in [
            "gpt-5-2025-08",
            "gpt-5-2025-8-07",
            "gpt-5-202508",
            "gpt-5-2025080",
            "gpt-5-2025-08-0x",
            "gpt-5-preview",
        ] {
            assert_eq!(key.match_tier(id), None, "{id}");
        }
    }

    #[test]
    fn one_vendor_prefix_matches_and_two_do_not() {
        let key = pattern("deepseek-v4-pro");
        assert_eq!(
            key.match_tier("deepseek/deepseek-v4-pro"),
            Some(MatchTier::Variant)
        );
        assert_eq!(key.match_tier("a/b/deepseek-v4-pro"), None);
        assert_eq!(key.match_tier("/deepseek-v4-pro"), None);
    }

    #[test]
    fn vendor_prefix_and_snapshot_combine() {
        assert_eq!(
            pattern("gpt-5").match_tier("openai/gpt-5-2025-08-07"),
            Some(MatchTier::Variant)
        );
    }

    #[test]
    fn glob_matches_the_full_id_and_the_unprefixed_id() {
        let glob = pattern("text-embedding-*");
        assert_eq!(
            glob.match_tier("text-embedding-3-large"),
            Some(MatchTier::Glob)
        );
        assert_eq!(
            glob.match_tier("openai/text-embedding-3-large"),
            Some(MatchTier::Glob)
        );
        assert_eq!(glob.match_tier("my-text-embedding-3"), None);
        assert_eq!(
            pattern("gpt-realtime*").match_tier("gpt-realtime"),
            Some(MatchTier::Glob)
        );
        assert_eq!(
            pattern("*-search-preview*").match_tier("gpt-4o-mini-search-preview-2025-03-11"),
            Some(MatchTier::Glob)
        );
        assert_eq!(
            pattern("*").match_tier("anything/at/all"),
            Some(MatchTier::Glob)
        );
        assert_eq!(
            pattern("a*b*c").match_tier("axxbyyc"),
            Some(MatchTier::Glob)
        );
        assert_eq!(pattern("a*b*c").match_tier("axxbyy"), None);
    }

    #[test]
    fn a_dot_between_digits_matches_a_dash() {
        assert_eq!(
            model_key("Anthropic/Claude-Opus-5.5"),
            "anthropic/claude-opus-5-5"
        );
        assert_eq!(
            pattern("claude-opus-5-5").match_tier("anthropic/claude-opus-5.5"),
            Some(MatchTier::Variant)
        );
        assert_eq!(
            pattern("claude-opus-5.5").match_tier("claude-opus-5-5"),
            Some(MatchTier::Exact)
        );
        assert_eq!(
            pattern("claude-*-4-5*").match_tier("anthropic/claude-haiku-4.5"),
            Some(MatchTier::Glob)
        );
        // Only between digits: other dots, and a dash that was never a dot,
        // stay as they are.
        assert_eq!(model_key("v1.beta.x"), "v1.beta.x");
        assert_eq!(model_key("gpt-6.2-sol"), "gpt-6-2-sol");
        assert_eq!(pattern("gpt-6.2-sol").match_tier("gpt-62-sol"), None);
        assert_eq!(pattern("gpt-5").match_tier("gpt-5.5"), None);
    }

    #[test]
    fn matching_ignores_ascii_case() {
        assert_eq!(pattern("GPT-5").match_tier("gpt-5"), Some(MatchTier::Exact));
        assert_eq!(
            pattern("gpt-5").match_tier("OpenAI/GPT-5"),
            Some(MatchTier::Variant)
        );
        assert_eq!(
            pattern("Text-*").match_tier("TEXT-x"),
            Some(MatchTier::Glob)
        );
    }

    #[test]
    fn openrouter_variant_suffix_is_not_stripped() {
        assert_eq!(
            pattern("deepseek-v4-pro").match_tier("deepseek/deepseek-v4-pro:free"),
            None
        );
        assert_eq!(
            pattern("*:free").match_tier("deepseek/deepseek-v4-pro:free"),
            Some(MatchTier::Glob)
        );
    }

    #[test]
    fn invalid_patterns_are_rejected() {
        for raw in ["", " gpt-5", "gpt-5 ", "gpt-**", "gpt\n5"] {
            assert!(ModelPattern::parse(raw).is_err(), "{raw:?}");
        }
        assert!(ModelPattern::parse(&"x".repeat(MAX_PATTERN_BYTES + 1)).is_err());
    }

    #[test]
    fn literal_chars_ignore_stars() {
        assert_eq!(pattern("gpt-*").literal_chars(), 4);
        assert_eq!(pattern("*").literal_chars(), 0);
    }
}
