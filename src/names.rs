//! The names of clients and tags: trimmed, not empty, not too long, and
//! unique per organisation without regard to case in every script.
//!
//! SQLite's `COLLATE NOCASE` only folds ASCII, so "Ørsta" and "ørsta" would
//! be two names. Each name has a key, the name in lower case as Rust writes
//! it, and the key has its own unique index (`migrations/0004`). The key is
//! never shown.

use rusqlite::ErrorCode;

/// The longest name of a client or a tag, in characters.
pub const MAX_NAME_CHARS: usize = 200;

/// Why a client or tag could not be saved.
#[derive(Debug)]
pub enum NameError {
    Empty,
    TooLong,
    /// Another client (or tag) has this name, in some case.
    Taken,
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
            NameError::NotFound => f.write_str("there is no such one"),
            NameError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for NameError {}

/// The key of a name: what two names must differ in to be two names.
pub fn key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// The name as it is stored (trimmed) and its key, or what is wrong.
pub fn checked(name: &str) -> Result<(String, String), NameError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(NameError::TooLong);
    }
    Ok((name.to_string(), key(name)))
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
