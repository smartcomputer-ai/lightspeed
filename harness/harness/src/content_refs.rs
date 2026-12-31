//! The reference that agents and people use for stored content, such as
//! `ref:3f9a2c1d4e7b5a60/report.pdf`.
//!
//! The characters after `ref:` are the start of the content's hash. They alone say which
//! content is meant, and the store finds it by them, in every session of the universe. What
//! follows the slash is a label: it gives a download its name and says what the bytes don't
//! show, such as that they are CSV.
//!
//! A reference is a pure function of the content and its name, so the text that a model
//! reads is the same in every request. It keeps nothing alive by itself.

use crate::{BlobRef, media::normalized_media_type};

pub const REF_PREFIX: &str = "ref:";
/// 64 bits of the hash.
pub const REF_HEX_LEN: usize = 16;

const MAX_LABEL_CHARS: usize = 60;
const MAX_EXTENSION_CHARS: usize = 10;

/// File extensions and what they stand for. The first one of a type is the one we write.
const EXTENSIONS: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("svg", "image/svg+xml"),
    ("pdf", "application/pdf"),
    ("txt", "text/plain"),
    ("md", "text/markdown"),
    ("markdown", "text/markdown"),
    ("csv", "text/csv"),
    ("html", "text/html"),
    ("htm", "text/html"),
    ("css", "text/css"),
    ("js", "text/javascript"),
    ("json", "application/json"),
    ("xml", "application/xml"),
    ("zip", "application/zip"),
    ("mp3", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("wav", "audio/wav"),
    ("ogg", "audio/ogg"),
    ("flac", "audio/flac"),
    ("webm", "video/webm"),
    ("mp4", "video/mp4"),
];

/// The start of a content's hash, as a reference has it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefStart(String);

impl RefStart {
    pub fn of(blob_ref: &BlobRef) -> Self {
        Self(hex(blob_ref)[..REF_HEX_LEN].to_owned())
    }

    /// Lowercase hex characters.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn matches(&self, blob_ref: &BlobRef) -> bool {
        hex(blob_ref).starts_with(&self.0)
    }
}

impl std::fmt::Display for RefStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{REF_PREFIX}{}", self.0)
    }
}

/// A reference as somebody wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrittenRef {
    pub start: RefStart,
    pub label: Option<String>,
}

impl WrittenRef {
    /// `None` for everything else, also for one with too few or too many characters.
    pub fn parse(value: &str) -> Option<Self> {
        let rest = value.strip_prefix(REF_PREFIX)?;
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (start, rest) = rest.split_at(end);
        let is_start = start.len() == REF_HEX_LEN
            && start
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        is_start.then(|| Self {
            start: RefStart(start.to_owned()),
            label: rest
                .strip_prefix('/')
                .map(|label| label.split(['?', '#']).next().unwrap_or_default())
                .filter(|label| !label.is_empty())
                .map(str::to_owned),
        })
    }
}

/// The reference that an agent sees. The label comes from the name, and from the type if
/// the name doesn't show it.
pub fn written_ref(blob_ref: &BlobRef, name: Option<&str>, media_type: Option<&str>) -> String {
    let start = RefStart::of(blob_ref);
    match label(name, media_type) {
        Some(label) => format!("{start}/{label}"),
        None => start.to_string(),
    }
}

/// What the extension of a name stands for.
pub fn media_type_of_name(name: &str) -> Option<&'static str> {
    let extension = extension(name)?.to_ascii_lowercase();
    EXTENSIONS
        .iter()
        .find(|(known, _)| *known == extension)
        .map(|(_, media_type)| *media_type)
}

/// Safe inside a Markdown link: no spaces, brackets or anything else that needs escaping.
fn label(name: Option<&str>, media_type: Option<&str>) -> Option<String> {
    let media_type = media_type.map(normalized_media_type);
    let known = EXTENSIONS
        .iter()
        .find(|(_, known)| Some(*known) == media_type.as_deref());
    let mut label = String::new();
    for character in name.unwrap_or_default().trim().chars() {
        // Some systems write an umlaut as its letter and a mark.
        let is_mark = matches!(character, '\u{300}'..='\u{36f}');
        if character.is_alphanumeric() || is_mark || matches!(character, '.' | '_' | '-') {
            label.push(character);
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
    }
    let label = label.trim_matches(['-', '.']);
    if label.is_empty() {
        // Text is what everybody assumes without a type.
        let (extension, media_type) = known.filter(|(extension, _)| *extension != "txt")?;
        let stem = match media_type.split('/').next() {
            Some(kind @ ("image" | "audio" | "video")) => kind,
            _ if *extension == "pdf" => "document",
            _ => "file",
        };
        return Some(format!("{stem}.{extension}"));
    }
    // `Results 2024.10` and `export.php` don't show a type that we know.
    let shown = media_type_of_name(label).is_some();
    let (stem, extension) = match (extension(label), known) {
        (extension, Some((known, _))) if !shown && (*known != "txt" || extension.is_none()) => {
            (label, *known)
        }
        (Some(extension), _) => (&label[..label.len() - extension.len() - 1], extension),
        (None, _) => (label, ""),
    };
    let stem: String = stem.chars().take(MAX_LABEL_CHARS).collect();
    let stem = stem.trim_end_matches(['-', '.']);
    Some(if extension.is_empty() {
        stem.to_owned()
    } else {
        format!("{stem}.{extension}")
    })
}

fn extension(name: &str) -> Option<&str> {
    let (stem, extension) = name.rsplit_once('.')?;
    (!stem.is_empty()
        && (1..=MAX_EXTENSION_CHARS).contains(&extension.len())
        && extension.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    .then_some(extension)
}

fn hex(blob_ref: &BlobRef) -> &str {
    blob_ref
        .as_str()
        .strip_prefix("sha256:")
        .expect("a blob ref is a sha256 hash")
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "ref:239f59ed55e737c7";

    fn payload() -> BlobRef {
        BlobRef::from_bytes(b"payload")
    }

    #[test]
    fn a_reference_is_the_start_of_the_hash_and_a_label() {
        assert_eq!(written_ref(&payload(), None, None), START);
        let written = written_ref(&payload(), Some("report.pdf"), None);
        assert_eq!(written, format!("{START}/report.pdf"));
        let parsed = WrittenRef::parse(&written).unwrap();
        assert!(parsed.start.matches(&payload()));
        assert!(!parsed.start.matches(&BlobRef::from_bytes(b"other")));
        assert_eq!(parsed.label.as_deref(), Some("report.pdf"));
    }

    #[test]
    fn only_the_characters_of_the_hash_count() {
        let start = RefStart::of(&payload());
        for (rest, label) in [
            ("", None),
            ("/", None),
            ("/renamed.txt", Some("renamed.txt")),
            ("/a b/c", Some("a b/c")),
            ("?later=1", None),
            ("#page=2", None),
            ("/a.pdf?later=1#page=2", Some("a.pdf")),
        ] {
            let parsed = WrittenRef::parse(&format!("{START}{rest}")).unwrap();
            assert_eq!(parsed.start, start, "{rest}");
            assert_eq!(parsed.label.as_deref(), label, "{rest}");
        }
        for wrong in [
            "",
            "ref:",
            "ref:239f59ed55e737c",
            "ref:239f59ed55e737c7a",
            "ref:239F59ED55E737C7",
            "239f59ed55e737c7",
            "media:239f59ed55e7",
            "/tmp/ref:239f59ed55e737c7",
        ] {
            assert_eq!(WrittenRef::parse(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn labels_are_safe_in_links_and_show_the_type() {
        let long = format!("{}.pdf", "a".repeat(200));
        let short = format!("{}.pdf", "a".repeat(60));
        for (name, media_type, label) in [
            (Some("Q3 report (final).pdf"), None, "Q3-report-final.pdf"),
            (Some("  Übersicht 2026.PDF "), None, "Übersicht-2026.PDF"),
            (Some("a|b]c.csv"), Some("text/csv"), "a-b-c.csv"),
            (Some("../../etc/passwd"), None, "etc-passwd"),
            (Some("data"), Some("text/csv; charset=utf-8"), "data.csv"),
            (Some("main.rs"), Some("text/plain"), "main.rs"),
            (
                Some("Results 2024.10"),
                Some("text/csv"),
                "Results-2024.10.csv",
            ),
            (Some("export.php"), Some("text/csv"), "export.php.csv"),
            (Some("photo.jpeg"), Some("image/png"), "photo.jpeg"),
            (Some("notes"), Some("text/plain"), "notes.txt"),
            (Some("U\u{308}ber.md"), None, "U\u{308}ber.md"),
            (Some("v1.2 notes"), Some("text/markdown"), "v1.2-notes.md"),
            (Some(long.as_str()), None, short.as_str()),
            (Some("()"), Some("image/png"), "image.png"),
            (None, Some("IMAGE/PNG"), "image.png"),
            (None, Some("application/pdf"), "document.pdf"),
            (None, Some("text/html"), "file.html"),
        ] {
            assert_eq!(
                written_ref(&payload(), name, media_type),
                format!("{START}/{label}"),
                "{name:?}"
            );
        }
        for (name, media_type) in [
            (None, Some("text/plain")),
            (None, Some("application/x-unknown")),
            (Some(" / "), None),
        ] {
            assert_eq!(written_ref(&payload(), name, media_type), START);
        }
    }

    #[test]
    fn an_extension_says_the_type() {
        assert_eq!(media_type_of_name("a.CSV"), Some("text/csv"));
        assert_eq!(media_type_of_name("a.tar.zip"), Some("application/zip"));
        for unknown in ["csv", ".csv", "a.", "a.rs"] {
            assert_eq!(media_type_of_name(unknown), None, "{unknown}");
        }
    }
}
