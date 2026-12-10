//! The built-in data compiled into the runtime.

use crate::CatalogSource;

/// Facts generated from models.dev by `scripts/generate_builtin.py`.
const MODELS_DEV: &str = include_str!("../builtin/models-dev.yaml");

/// Reviewed Lightspeed data applied after the generated facts: effort lists,
/// API kinds, visibility and setting defaults.
const LIGHTSPEED: &str = include_str!("../builtin/lightspeed.yaml");

/// The built-in files in the order they apply. Together they are the
/// built-in layer.
pub const BUILTIN_SOURCES: [CatalogSource<'static>; 2] = [
    CatalogSource {
        name: "builtin/models-dev.yaml",
        text: MODELS_DEV,
    },
    CatalogSource {
        name: "builtin/lightspeed.yaml",
        text: LIGHTSPEED,
    },
];

/// The models.dev revision a generated file names in its header
/// (`# Source: models.dev (…) at revision <sha>,`), if it names one.
pub(crate) fn source_revision(text: &str) -> Option<String> {
    text.lines()
        .take_while(|line| line.starts_with('#'))
        .find_map(|line| line.split_once(" at revision "))
        .map(|(_, rest)| {
            rest.split(|ch: char| ch == ',' || ch.is_whitespace())
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .filter(|revision| !revision.is_empty())
}
