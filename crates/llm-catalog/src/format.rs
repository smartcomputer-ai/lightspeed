//! The catalog file format. Every struct denies unknown fields, so a misspelt
//! key is an error with a line and column. Rules that span several fields are
//! checked afterwards in [`validate`], which reports a key path.

use crate::error::CatalogError;
use crate::pattern::ModelPattern;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;

/// The only file format version this crate reads.
pub const CATALOG_VERSION: u32 = 1;

/// API kind of OpenAI's transcription endpoint; every other known kind runs agents.
pub const TRANSCRIPTION_API_KIND: &str = "openai:audio-transcriptions";

/// API kinds that run agents.
pub const AGENT_API_KINDS: &[&str] = &[
    "openai:responses",
    "openai:completions",
    "anthropic:messages",
];

/// Longest provider id accepted, the same bound vault provider ids have.
const MAX_PROVIDER_ID_BYTES: usize = 128;

/// One catalog file: the built-in data and deployment files share it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CatalogFile {
    pub version: CatalogVersion,
    /// Whether the file still has the removed `defaultModels` section, which
    /// [`validate`] refuses with its key path.
    #[serde(default, rename = "defaultModels", deserialize_with = "present")]
    pub(crate) retired_default_models: bool,
    /// Model entries that apply wherever a model is served, by key.
    #[serde(default, deserialize_with = "model_map")]
    pub models: BTreeMap<String, GeneralModelEntry>,
    /// Sections specific to one provider id.
    #[serde(default, deserialize_with = "provider_map")]
    pub providers: BTreeMap<String, ProviderSection>,
}

/// The file format version; only [`CATALOG_VERSION`] is accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogVersion(u32);

impl CatalogVersion {
    pub fn get(self) -> u32 {
        self.0
    }
}

impl<'de> Deserialize<'de> for CatalogVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct VersionVisitor;
        impl Visitor<'_> for VersionVisitor {
            type Value = CatalogVersion;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "catalog version {CATALOG_VERSION}")
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<CatalogVersion, E> {
                if value == u64::from(CATALOG_VERSION) {
                    Ok(CatalogVersion(CATALOG_VERSION))
                } else {
                    Err(E::custom(format!(
                        "unsupported catalog version {value}; expected {CATALOG_VERSION}"
                    )))
                }
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<CatalogVersion, E> {
                Err(E::custom(format!(
                    "unsupported catalog version {value}; expected {CATALOG_VERSION}"
                )))
            }
        }
        deserializer.deserialize_u64(VersionVisitor)
    }
}

/// Everything specific to one provider id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderSection {
    /// When present, only matching models are listed and usable.
    #[serde(default, deserialize_with = "allow_list")]
    pub allow: Option<Vec<ModelPattern>>,
    /// Matching models are never listed and are refused.
    #[serde(default, deserialize_with = "pattern_list")]
    pub deny: Option<Vec<ModelPattern>>,
    #[serde(default, deserialize_with = "model_map")]
    pub models: BTreeMap<String, ModelEntry>,
}

/// A top-level `models` entry. It has the fields of [`ModelEntry`] but
/// refuses `pricing` and `apiKinds`, which only mean something for one
/// provider.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct GeneralModelEntry(pub ModelEntry);

/// What a file says about the models one key matches.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelEntry {
    /// Further ids or globs this entry matches.
    #[serde(default, rename = "match", skip_serializing_if = "Vec::is_empty")]
    pub match_: Vec<ModelPattern>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<ReleaseDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<LimitFacts>,
    #[serde(
        default,
        deserialize_with = "input_types",
        skip_serializing_if = "Option::is_none"
    )]
    pub input: Option<Vec<InputType>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// Effort values in the provider's vocabulary; `[]` means no reasoning control.
    #[serde(
        default,
        deserialize_with = "reasoning_efforts",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_efforts: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "api_kinds",
        skip_serializing_if = "Option::is_none"
    )]
    pub api_kinds: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<SettingDefaults>,
}

/// An input type a model accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InputType {
    Text,
    Image,
    Pdf,
}

impl InputType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Pdf => "pdf",
        }
    }
}

/// Whether a model is listed. `hidden` only affects listing; `denied` also
/// refuses the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    #[default]
    Shown,
    Hidden,
    Denied,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shown => "shown",
            Self::Hidden => "hidden",
            Self::Denied => "denied",
        }
    }
}

/// Token limits. `input` is the input limit; `context` is a window shared by
/// input and output. Each is between 1 and `u32::MAX`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LimitFacts {
    #[serde(
        default,
        deserialize_with = "token_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub input: Option<u64>,
    #[serde(
        default,
        deserialize_with = "token_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<u64>,
    #[serde(
        default,
        deserialize_with = "token_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub context: Option<u64>,
}

impl LimitFacts {
    pub fn is_empty(&self) -> bool {
        self.input.is_none() && self.output.is_none() && self.context.is_none()
    }
}

/// Prices in USD per million tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Pricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<UsdPerMillion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<UsdPerMillion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<UsdPerMillion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<UsdPerMillion>,
}

impl Pricing {
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
    }
}

/// Values for settings a session leaves unset.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(
        default,
        deserialize_with = "max_output_tokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionDefault>,
}

impl SettingDefaults {
    pub fn is_empty(&self) -> bool {
        self.reasoning_effort.is_none()
            && self.max_output_tokens.is_none()
            && self.compaction.is_none()
    }
}

/// A compaction policy default, in the shape of the public session
/// `compaction` setting (tagged by `mode`). A threshold the mode does not
/// take is an error, as any unknown field is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "CompactionFields")]
pub enum CompactionDefault {
    Disabled,
    ProviderTriggered {
        compact_threshold_tokens: Option<u32>,
    },
    ProviderStandalone {
        compact_threshold_tokens: Option<u32>,
        target_tokens: Option<u32>,
    },
}

/// The written form of [`CompactionDefault`]. A derived internally tagged
/// enum would let a unit variant (`disabled`) ignore extra fields even with
/// `deny_unknown_fields`, so the fields are read flat and checked per mode.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CompactionFields {
    mode: CompactionMode,
    #[serde(default)]
    compact_threshold_tokens: Option<u32>,
    #[serde(default)]
    target_tokens: Option<u32>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum CompactionMode {
    Disabled,
    ProviderTriggered,
    ProviderStandalone,
}

impl TryFrom<CompactionFields> for CompactionDefault {
    type Error = String;

    fn try_from(fields: CompactionFields) -> Result<Self, String> {
        let CompactionFields {
            mode,
            compact_threshold_tokens,
            target_tokens,
        } = fields;
        match mode {
            CompactionMode::Disabled => {
                if compact_threshold_tokens.is_some() || target_tokens.is_some() {
                    return Err(
                        "compaction mode disabled takes no compactThresholdTokens or targetTokens"
                            .to_owned(),
                    );
                }
                Ok(Self::Disabled)
            }
            CompactionMode::ProviderTriggered => {
                if target_tokens.is_some() {
                    return Err(
                        "compaction mode providerTriggered takes no targetTokens".to_owned()
                    );
                }
                Ok(Self::ProviderTriggered {
                    compact_threshold_tokens,
                })
            }
            CompactionMode::ProviderStandalone => Ok(Self::ProviderStandalone {
                compact_threshold_tokens,
                target_tokens,
            }),
        }
    }
}

/// Written back in the form it is read: tagged by `mode`.
impl Serialize for CompactionDefault {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Written {
            mode: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            compact_threshold_tokens: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            target_tokens: Option<u32>,
        }
        let (mode, compact_threshold_tokens, target_tokens) = match *self {
            Self::Disabled => ("disabled", None, None),
            Self::ProviderTriggered {
                compact_threshold_tokens,
            } => ("providerTriggered", compact_threshold_tokens, None),
            Self::ProviderStandalone {
                compact_threshold_tokens,
                target_tokens,
            } => (
                "providerStandalone",
                compact_threshold_tokens,
                target_tokens,
            ),
        };
        Written {
            mode,
            compact_threshold_tokens,
            target_tokens,
        }
        .serialize(serializer)
    }
}

/// A non-negative decimal price, normalized (`2.50` is `2.5`, `3.0` is `3`).
/// Read from a YAML number or a decimal string.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UsdPerMillion(String);

impl UsdPerMillion {
    /// Parses a decimal string of digits with an optional fraction.
    pub fn parse(value: &str) -> Result<Self, String> {
        let invalid =
            || format!("price {value:?} must be a non-negative decimal number such as 2.5");
        let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
        let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        if whole.is_empty() || !digits(whole) || !digits(fraction) {
            return Err(invalid());
        }
        if value.contains('.') && fraction.is_empty() {
            return Err(invalid());
        }
        let whole = whole.trim_start_matches('0');
        let whole = if whole.is_empty() { "0" } else { whole };
        let fraction = fraction.trim_end_matches('0');
        Ok(Self(if fraction.is_empty() {
            whole.to_owned()
        } else {
            format!("{whole}.{fraction}")
        }))
    }

    /// From a YAML float; rejects negative and non-finite values.
    pub fn from_f64(value: f64) -> Result<Self, String> {
        if !value.is_finite() || value < 0.0 {
            return Err(format!(
                "price {value} must be a finite, non-negative number"
            ));
        }
        // `Display` for f64 never uses an exponent.
        Self::parse(&format!("{value}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for UsdPerMillion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A decimal string, so no precision is lost.
impl Serialize for UsdPerMillion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for UsdPerMillion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct PriceVisitor;
        impl Visitor<'_> for PriceVisitor {
            type Value = UsdPerMillion;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a non-negative price in USD per million tokens")
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<UsdPerMillion, E> {
                Ok(UsdPerMillion(value.to_string()))
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<UsdPerMillion, E> {
                u64::try_from(value)
                    .map(|value| UsdPerMillion(value.to_string()))
                    .map_err(|_| E::custom(format!("price {value} must not be negative")))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<UsdPerMillion, E> {
                UsdPerMillion::from_f64(value).map_err(E::custom)
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<UsdPerMillion, E> {
                UsdPerMillion::parse(value).map_err(E::custom)
            }
        }
        deserializer.deserialize_any(PriceVisitor)
    }
}

/// A calendar date written `YYYY-MM-DD`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReleaseDate {
    year: u16,
    month: u8,
    day: u8,
}

impl ReleaseDate {
    pub fn parse(value: &str) -> Result<Self, String> {
        let invalid = || format!("release date {value:?} must be a calendar date YYYY-MM-DD");
        let bytes = value.as_bytes();
        let shaped = bytes.len() == 10
            && bytes.iter().enumerate().all(|(index, byte)| {
                if matches!(index, 4 | 7) {
                    *byte == b'-'
                } else {
                    byte.is_ascii_digit()
                }
            });
        if !shaped {
            return Err(invalid());
        }
        let year: u16 = value[0..4].parse().map_err(|_| invalid())?;
        let month: u8 = value[5..7].parse().map_err(|_| invalid())?;
        let day: u8 = value[8..10].parse().map_err(|_| invalid())?;
        let leap =
            (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return Err(invalid()),
        };
        if year == 0 || day == 0 || day > days {
            return Err(invalid());
        }
        Ok(Self { year, month, day })
    }

    pub fn year(self) -> u16 {
        self.year
    }

    pub fn month(self) -> u8 {
        self.month
    }

    pub fn day(self) -> u8 {
        self.day
    }
}

impl fmt::Display for ReleaseDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl Serialize for ReleaseDate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ReleaseDate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DateVisitor;
        impl Visitor<'_> for DateVisitor {
            type Value = ReleaseDate;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a date YYYY-MM-DD")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<ReleaseDate, E> {
                ReleaseDate::parse(value).map_err(E::custom)
            }
        }
        deserializer.deserialize_str(DateVisitor)
    }
}

// ---------------------------------------------------------------------------
// Field helpers. Checks run inside visitors, so serde_yaml reports the
// location of the offending value rather than of its parent mapping.

/// Accepts any value and records that the key was there.
fn present<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    de::IgnoredAny::deserialize(deserializer).map(|_| true)
}

fn token_limit<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer
        .deserialize_u64(PositiveVisitor {
            max: u64::from(u32::MAX),
            what: "a token limit",
        })
        .map(Some)
}

fn max_output_tokens<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = deserializer.deserialize_u64(PositiveVisitor {
        max: u64::from(u32::MAX),
        what: "maxOutputTokens",
    })?;
    Ok(u32::try_from(value).ok())
}

struct PositiveVisitor {
    max: u64,
    what: &'static str,
}

impl Visitor<'_> for PositiveVisitor {
    type Value = u64;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} between 1 and {}", self.what, self.max)
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<u64, E> {
        if value == 0 || value > self.max {
            return Err(E::custom(format!(
                "{} must be between 1 and {}, got {value}",
                self.what, self.max
            )));
        }
        Ok(value)
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<u64, E> {
        match u64::try_from(value) {
            Ok(value) => self.visit_u64(value),
            Err(_) => Err(E::custom(format!(
                "{} must be between 1 and {}, got {value}",
                self.what, self.max
            ))),
        }
    }
}

/// Reads a sequence and checks it as a whole inside the visitor.
fn checked_seq<'de, D, T>(
    deserializer: D,
    expecting: &'static str,
    check: fn(&[T]) -> Result<(), String>,
) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct SeqVisitor<T> {
        expecting: &'static str,
        check: fn(&[T]) -> Result<(), String>,
        marker: PhantomData<T>,
    }
    impl<'de, T: Deserialize<'de>> Visitor<'de> for SeqVisitor<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.expecting)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut items = Vec::new();
            while let Some(item) = seq.next_element()? {
                items.push(item);
            }
            (self.check)(&items).map_err(de::Error::custom)?;
            Ok(items)
        }
    }
    deserializer.deserialize_seq(SeqVisitor {
        expecting,
        check,
        marker: PhantomData,
    })
}

fn no_duplicates<T: Ord + fmt::Debug>(items: &[T], what: &str) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for item in items {
        if !seen.insert(item) {
            return Err(format!("{what} lists {item:?} more than once"));
        }
    }
    Ok(())
}

fn input_types<'de, D>(deserializer: D) -> Result<Option<Vec<InputType>>, D::Error>
where
    D: Deserializer<'de>,
{
    checked_seq(
        deserializer,
        "a list of input types",
        |items: &[InputType]| {
            if !items.contains(&InputType::Text) {
                return Err("input must include text".to_owned());
            }
            no_duplicates(items, "input")
        },
    )
    .map(Some)
}

fn reasoning_efforts<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    checked_seq(
        deserializer,
        "a list of reasoning efforts",
        |items: &[String]| {
            if let Some(bad) = items
                .iter()
                .find(|item| item.is_empty() || item.trim() != item.as_str())
            {
                return Err(format!(
                    "reasoning effort {bad:?} must be non-empty without surrounding whitespace"
                ));
            }
            no_duplicates(items, "reasoningEfforts")
        },
    )
    .map(Some)
}

fn api_kinds<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    checked_seq(deserializer, "a list of API kinds", |items: &[String]| {
        if items.is_empty() {
            return Err("apiKinds must name at least one API kind".to_owned());
        }
        if let Some(unknown) = items.iter().find(|kind| !is_known_api_kind(kind)) {
            return Err(format!(
                "unknown API kind {unknown:?}; expected one of {}, {TRANSCRIPTION_API_KIND}",
                AGENT_API_KINDS.join(", ")
            ));
        }
        no_duplicates(items, "apiKinds")
    })
    .map(Some)
}

fn allow_list<'de, D>(deserializer: D) -> Result<Option<Vec<ModelPattern>>, D::Error>
where
    D: Deserializer<'de>,
{
    checked_seq(
        deserializer,
        "a list of model patterns",
        |items: &[ModelPattern]| {
            if items.is_empty() {
                Err(
                    "allow must name at least one model pattern; omit it to allow every model"
                        .to_owned(),
                )
            } else {
                Ok(())
            }
        },
    )
    .map(Some)
}

fn pattern_list<'de, D>(deserializer: D) -> Result<Option<Vec<ModelPattern>>, D::Error>
where
    D: Deserializer<'de>,
{
    checked_seq(
        deserializer,
        "a list of model patterns",
        |_: &[ModelPattern]| Ok(()),
    )
    .map(Some)
}

pub(crate) fn is_known_api_kind(kind: &str) -> bool {
    kind == TRANSCRIPTION_API_KIND || AGENT_API_KINDS.contains(&kind)
}

/// A mapping whose keys are checked one by one (so an error points at the
/// key) and must be unique.
fn checked_map<'de, D, V>(
    deserializer: D,
    expecting: &'static str,
    check_key: fn(&str, &BTreeMap<String, V>) -> Result<(), String>,
) -> Result<BTreeMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct KeySeed<'a, V> {
        entries: &'a BTreeMap<String, V>,
        check_key: fn(&str, &BTreeMap<String, V>) -> Result<(), String>,
    }
    impl<'de, V> DeserializeSeed<'de> for KeySeed<'_, V> {
        type Value = String;
        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
            deserializer.deserialize_str(self)
        }
    }
    impl<V> Visitor<'_> for KeySeed<'_, V> {
        type Value = String;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a string key")
        }
        fn visit_str<E: de::Error>(self, key: &str) -> Result<String, E> {
            if self.entries.contains_key(key) {
                return Err(E::custom(format!("duplicate key {key:?}")));
            }
            (self.check_key)(key, self.entries).map_err(E::custom)?;
            Ok(key.to_owned())
        }
    }

    struct MapVisitor<V> {
        expecting: &'static str,
        check_key: fn(&str, &BTreeMap<String, V>) -> Result<(), String>,
    }
    impl<'de, V: Deserialize<'de>> Visitor<'de> for MapVisitor<V> {
        type Value = BTreeMap<String, V>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.expecting)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            loop {
                let seed = KeySeed {
                    entries: &entries,
                    check_key: self.check_key,
                };
                let Some(key) = map.next_key_seed(seed)? else {
                    break;
                };
                let value = map.next_value()?;
                entries.insert(key, value);
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_map(MapVisitor {
        expecting,
        check_key,
    })
}

fn model_map<'de, D, V>(deserializer: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    checked_map(
        deserializer,
        "a mapping of model keys to entries",
        |key, _| ModelPattern::parse(key).map(drop),
    )
}

fn provider_map<'de, D>(deserializer: D) -> Result<BTreeMap<String, ProviderSection>, D::Error>
where
    D: Deserializer<'de>,
{
    checked_map(
        deserializer,
        "a mapping of provider ids to sections",
        |key, entries| {
            validate_provider_id(key)?;
            if let Some(other) = entries.keys().find(|other| other.eq_ignore_ascii_case(key)) {
                return Err(format!(
                    "provider {key:?} repeats {other:?}; provider ids are compared without case"
                ));
            }
            Ok(())
        },
    )
}

/// The rules vault provider ids follow: 1 to 128 bytes without whitespace or
/// control characters. Any id a vault accepts can be described here.
pub(crate) fn validate_provider_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("a provider id must not be empty".to_owned());
    }
    if id.len() > MAX_PROVIDER_ID_BYTES {
        return Err(format!(
            "provider id {id:?} is longer than {MAX_PROVIDER_ID_BYTES} bytes"
        ));
    }
    if id.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(format!(
            "provider id {id:?} must not contain whitespace or control characters"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Cross-field validation, reported with a key path.

/// Checks the rules that span fields or depend on where an entry sits.
pub(crate) fn validate(file: &str, catalog: &CatalogFile) -> Result<(), CatalogError> {
    if catalog.retired_default_models {
        return Err(CatalogError::invalid(
            file,
            "defaultModels",
            "default models are no longer part of the model catalog; set them per universe, with a template or models/defaults/put",
        ));
    }
    for (key, entry) in &catalog.models {
        let path = format!("models.{}", quote(key));
        let entry = &entry.0;
        if entry.pricing.is_some() {
            return Err(CatalogError::invalid(
                file,
                format!("{path}.pricing"),
                "pricing is accepted only under providers.<id>.models, so a price never reaches a provider that does not charge it",
            ));
        }
        if entry.api_kinds.is_some() {
            return Err(CatalogError::invalid(
                file,
                format!("{path}.apiKinds"),
                "apiKinds is accepted only under providers.<id>.models",
            ));
        }
        validate_entry(file, &path, entry)?;
    }
    for (provider, section) in &catalog.providers {
        for (key, entry) in &section.models {
            let path = format!(
                "providers.{}.models.{}",
                provider_segment(provider),
                quote(key)
            );
            validate_entry(file, &path, entry)?;
        }
    }
    Ok(())
}

fn validate_entry(file: &str, path: &str, entry: &ModelEntry) -> Result<(), CatalogError> {
    let field = |name: &str| format!("{path}.{name}");
    if entry
        .name
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
    {
        return Err(CatalogError::invalid(
            file,
            field("name"),
            "name must not be empty",
        ));
    }
    if entry.limits.is_some_and(|limits| limits.is_empty()) {
        return Err(CatalogError::invalid(
            file,
            field("limits"),
            "limits must set at least one of input, output, context",
        ));
    }
    if entry.pricing.as_ref().is_some_and(Pricing::is_empty) {
        return Err(CatalogError::invalid(
            file,
            field("pricing"),
            "pricing must set at least one of input, output, cacheRead, cacheWrite",
        ));
    }
    match (&entry.reason, entry.visibility) {
        (Some(_), None) => {
            return Err(CatalogError::invalid(
                file,
                field("reason"),
                "reason explains a visibility; set visibility with it",
            ));
        }
        (Some(reason), Some(_)) if reason.trim().is_empty() => {
            return Err(CatalogError::invalid(
                file,
                field("reason"),
                "reason must not be empty",
            ));
        }
        _ => {}
    }
    let Some(effort) = entry
        .defaults
        .as_ref()
        .and_then(|defaults| defaults.reasoning_effort.as_ref())
    else {
        return Ok(());
    };
    if effort.is_empty() || effort.trim() != effort {
        return Err(CatalogError::invalid(
            file,
            field("defaults.reasoningEffort"),
            "reasoningEffort must be non-empty without surrounding whitespace",
        ));
    }
    if let Some(efforts) = &entry.reasoning_efforts
        && !efforts.contains(effort)
    {
        return Err(CatalogError::invalid(
            file,
            field("defaults.reasoningEffort"),
            format!(
                "default reasoning effort {effort:?} is not one of this entry's reasoningEfforts [{}]",
                efforts.join(", ")
            ),
        ));
    }
    Ok(())
}

/// A model key in a key path: always quoted, since keys hold `.`, `*` and `/`.
fn quote(key: &str) -> String {
    format!("{key:?}")
}

/// A provider id in a key path: bare when it is a plain word, quoted when it
/// holds `.` or another character that would make the path ambiguous.
fn provider_segment(provider: &str) -> String {
    if provider
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
    {
        provider.to_owned()
    } else {
        quote(provider)
    }
}
