//! The names of clients and tags: trimmed, composed (NFC), not empty, not
//! too long, free of invisible and control characters, and unique per
//! organisation without regard to case in every script.
//!
//! SQLite's `COLLATE NOCASE` only folds ASCII, so "Ørsta" and "ørsta" would
//! be two names. Each name has a key, the name with full Unicode case folding
//! on its canonical decomposition (so "Straße" and "STRASSE", or a composed
//! and a decomposed "Å", have one key), and the key has its own unique index
//! (`migrations/0004`). The key is never shown.

use caseless::Caseless as _;
use rusqlite::ErrorCode;
use unicode_normalization::UnicodeNormalization as _;

/// The longest name of a client or a tag, in characters.
pub const MAX_NAME_CHARS: usize = 200;

/// Why a client or tag could not be saved.
#[derive(Debug)]
pub enum NameError {
    Empty,
    TooLong,
    /// Another client (or tag) has this name, in some case.
    Taken,
    /// A control, zero-width or text-direction character.
    BadChars,
    NotFound,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for NameError {
    fn from(e: rusqlite::Error) -> Self {
        // The unique index is the last line of defence when two writers
        // race; it means the same as the check before it.
        if let rusqlite::Error::SqliteFailure(f, Some(msg)) = &e
            && f.code == ErrorCode::ConstraintViolation
            && msg.contains("UNIQUE constraint failed")
            && msg.contains("name")
        {
            return NameError::Taken;
        }
        NameError::Db(e)
    }
}

impl std::fmt::Display for NameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NameError::Empty => f.write_str("the name is empty"),
            NameError::TooLong => write!(f, "the name is over {MAX_NAME_CHARS} characters"),
            NameError::Taken => f.write_str("there is already one with this name"),
            NameError::BadChars => f.write_str("the name has an invisible or control character"),
            NameError::NotFound => f.write_str("there is no such one"),
            NameError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for NameError {}

/// The key of a name: what two names must differ in to be two names. Full
/// case folding of the canonical decomposition, as Unicode defines canonical
/// caseless matching.
pub fn key(name: &str) -> String {
    name.trim()
        .nfd()
        .default_case_fold()
        .nfd()
        .collect::<String>()
}

/// Characters a name cannot have: they are invisible or change how the text
/// reads, so two names that look the same would be two names.
fn is_bad(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            // Zero-width space, non-joiner, joiner, left-to-right and
            // right-to-left marks.
            '\u{200B}'..='\u{200F}'
            // Embeddings and overrides, word joiner and invisible operators.
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            // Isolates.
            | '\u{2066}'..='\u{2069}'
            // Arabic letter mark, byte order mark, interlinear annotations.
            | '\u{061C}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
        )
}

/// The name as it is stored (trimmed and composed) and its key, or what is
/// wrong.
pub fn checked(name: &str) -> Result<(String, String), NameError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name.chars().any(is_bad) {
        return Err(NameError::BadChars);
    }
    let name: String = name.nfc().collect();
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(NameError::TooLong);
    }
    let key = key(&name);
    Ok((name, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_fold_case_outside_ascii() {
        assert_eq!(key("  Ørsta "), key("ørsta"));
        assert_eq!(key("ÅSE"), key("åse"));
        assert_ne!(key("Kunde"), key("Kunder"));
    }

    #[test]
    fn keys_use_full_case_folding_and_canonical_forms() {
        assert_eq!(key("Straße"), key("STRASSE"));
        assert_eq!(key("ẞ"), key("ss"));
        assert_eq!(key("ΟΔΟΣ"), key("οδος"));
        assert_eq!(key("ǅ"), key("ǆ"));
        // A composed Å and an A with a combining ring are one name.
        assert_eq!(key("\u{C5}se"), key("A\u{30A}se"));
        assert_eq!(key("\u{C5}se"), key("\u{E5}SE"));
        assert_ne!(key("Åse"), key("Ase"));
    }

    #[test]
    fn names_are_stored_composed() {
        let (name, key_) = checked("A\u{30A}se").unwrap();
        assert_eq!(name, "\u{C5}se");
        assert_eq!(key_, key("åse"));
    }

    #[test]
    fn invisible_and_control_characters_are_refused() {
        for bad in [
            "a\u{200B}b",
            "x\u{200D}",
            "\u{202E}evil",
            "a\u{2066}b",
            "a\u{FEFF}",
            "a\u{0}b",
            "line\nbreak",
            "tab\there",
            "a\u{61C}b",
        ] {
            assert!(matches!(checked(bad), Err(NameError::BadChars)), "{bad:?}");
        }
        // Spaces inside, accents and other scripts are fine.
        assert!(checked("Ørsta kommune").is_ok());
        assert!(checked("日本語 クライアント").is_ok());
        assert!(checked("مرحبا").is_ok());
        // Only invisible characters is not "empty" but still refused.
        assert!(matches!(checked("\u{200B}"), Err(NameError::BadChars)));
        assert!(matches!(checked("  "), Err(NameError::Empty)));
    }

    #[test]
    fn names_are_trimmed_and_bounded() {
        assert_eq!(checked("  Kunde ").unwrap().0, "Kunde");
        assert!(matches!(checked(" \t"), Err(NameError::Empty)));
        assert!(checked(&"a".repeat(MAX_NAME_CHARS)).is_ok());
        assert!(matches!(
            checked(&"a".repeat(MAX_NAME_CHARS + 1)),
            Err(NameError::TooLong)
        ));
        // Characters, not bytes.
        assert!(checked(&"ø".repeat(MAX_NAME_CHARS)).is_ok());
    }
}
