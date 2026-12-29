//! Names and descriptions that somebody else chose, inside text for a model.
//!
//! A program can give a file any name, also one with line breaks and sentences that
//! look like ours. Whatever comes from a machine, a workspace or a person goes through
//! [`quoted`], so that it stays recognizable as a name.

/// Characters of a path or a message that a model gets to see.
pub const MAX_NAME_CHARS: usize = 200;

/// `text` in double quotes on one line. Control characters and those that change the
/// direction of text are escaped, and the middle of a long one is left out.
pub fn quoted(text: &str, max_chars: usize) -> String {
    shortened(text, max_chars, true)
}

/// The same without the quotes, for a field of a JSON document, which has its own.
pub fn unquoted(text: &str, max_chars: usize) -> String {
    shortened(text, max_chars, false)
}

fn shortened(text: &str, max_chars: usize, quotes: bool) -> String {
    let count = text.chars().count();
    let mut quoted = String::with_capacity(text.len().min(max_chars) + 2);
    let quote = if quotes { "\"" } else { "" };
    quoted.push_str(quote);
    if count <= max_chars {
        text.chars()
            .for_each(|character| push(&mut quoted, character, quotes));
    } else {
        // The end of a path says more than its middle.
        let tail = max_chars / 3;
        for character in text.chars().take(max_chars - tail) {
            push(&mut quoted, character, quotes);
        }
        quoted.push('…');
        for character in text.chars().skip(count - tail) {
            push(&mut quoted, character, quotes);
        }
    }
    quoted.push_str(quote);
    quoted
}

fn push(quoted: &mut String, character: char, quotes: bool) {
    match character {
        '"' | '\\' if quotes => {
            quoted.push('\\');
            quoted.push(character);
        }
        '\n' => quoted.push_str("\\n"),
        '\r' => quoted.push_str("\\r"),
        '\t' => quoted.push_str("\\t"),
        character if character.is_control() || is_invisible(character) => {
            quoted.push_str(&character.escape_unicode().to_string());
        }
        character => quoted.push(character),
    }
}

/// Line separators, direction marks, tags and other characters without a shape.
fn is_invisible(character: char) -> bool {
    matches!(
        character,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_stays_one_quoted_line() {
        assert_eq!(quoted("Ablage für März.md", 50), "\"Ablage für März.md\"");
        assert_eq!(
            quoted("a\"]\n\\\u{202e}\u{7}", 50),
            r#""a\"]\n\\\u{202e}\u{7}""#
        );
    }

    #[test]
    fn a_name_for_a_document_only_loses_what_nobody_sees() {
        assert_eq!(
            unquoted("a \"b\" \\ c\n\u{202e}", 50),
            r#"a "b" \ c\n\u{202e}"#
        );
    }

    #[test]
    fn a_long_name_loses_its_middle() {
        let long = format!("{}/SKILL.md", "ä".repeat(500));
        let short = quoted(&long, 30);
        assert_eq!(short.chars().count(), 33);
        assert!(
            short.starts_with("\"ää") && short.ends_with("/SKILL.md\""),
            "{short}"
        );
        assert_eq!(quoted("abc", 3), "\"abc\"");
    }
}
