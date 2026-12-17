// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One check for the names and short values people type into the API.
//!
//! A display name (a funnel, a survey, a saved search, a token) ends up in
//! logs, audit entries, emails, CLI tables and terminal output, not only in
//! the console. A line break or an escape sequence in one forges log lines or
//! repaints a terminal, and a bidirectional override makes it render as a
//! different name in a list. [`display_name`] is the single rule every create
//! and rename applies: surrounding whitespace is trimmed, the rest must be
//! non-empty, within a character limit, and free of control characters and of
//! the invisible formatting characters that reorder or hide text.
//!
//! [`env_var_key`] is the rule for an environment variable name: the shape a
//! container runtime accepts (`discovery.type` included), so a bad key is
//! refused when it is saved rather than failing the next deployment.
//! [`identifier_env_var_key`] is the stricter shell-identifier rule for names
//! a shell or a Compose file also interpolates, such as secrets. [`check_length`] bounds a free-form value
//! before it reaches a column with a size limit, so the caller gets a 400 that
//! names the field instead of a database error.
//!
//! The checks run when a value is written. A record saved before them keeps
//! loading, and an update checks a name only when it changes, so such a record
//! can still be edited and renamed.
//!
//! The NUL character is refused before any of this by
//! [`crate::json_body_guard`] for every JSON body; it is a control character
//! here too, so a value that reaches these checks by another route is still
//! refused.

/// Longest environment variable name, in bytes. Every accepted name is ASCII.
pub const MAX_ENV_VAR_KEY_LEN: usize = 255;

/// How many characters of a refused value an error repeats, so a huge input
/// is not copied whole into a response or a log line.
const MAX_ECHOED_CHARS: usize = 64;

/// Why a name or value was refused. `field` is the request field, so the
/// message points at what to fix.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    /// Nothing is left after trimming surrounding whitespace.
    #[error("{field} cannot be empty")]
    Empty { field: &'static str },

    /// Longer than the field allows, in characters (bytes for an
    /// environment variable name, which is ASCII).
    #[error("{field} is {length} characters long; the maximum is {max}")]
    TooLong {
        field: &'static str,
        length: usize,
        max: usize,
    },

    /// A control character (Unicode category Cc, which includes line breaks,
    /// tabs and ESC) or a Unicode line or paragraph separator.
    #[error(
        "{field} contains the control character {codepoint} at position {position}; \
         line breaks, tabs and escape sequences are not allowed"
    )]
    ControlCharacter {
        field: &'static str,
        /// 1-based character position.
        position: usize,
        /// `U+XXXX`.
        codepoint: String,
    },

    /// A bidirectional override, embedding, isolate or mark, or a zero-width
    /// character that hides text.
    #[error(
        "{field} contains the invisible formatting character {codepoint} at position \
         {position}; characters that reorder or hide text are not allowed"
    )]
    InvisibleCharacter {
        field: &'static str,
        /// 1-based character position.
        position: usize,
        /// `U+XXXX`.
        codepoint: String,
    },

    /// Not a name a container runtime accepts as an environment variable.
    #[error("{field} {key} is not a valid environment variable name: {reason}")]
    InvalidEnvVarKey {
        field: &'static str,
        /// The refused key, quoted and escaped, shortened when long.
        key: String,
        reason: String,
    },
}

impl NameError {
    /// The request field the error is about.
    pub fn field(&self) -> &'static str {
        match self {
            NameError::Empty { field }
            | NameError::TooLong { field, .. }
            | NameError::ControlCharacter { field, .. }
            | NameError::InvisibleCharacter { field, .. }
            | NameError::InvalidEnvVarKey { field, .. } => field,
        }
    }
}

/// A character that changes how text around it is ordered or hides text,
/// without being visible itself. Zero-width joiner and non-joiner (U+200C,
/// U+200D) are allowed: emoji sequences and several scripts need them.
fn is_invisible_formatting(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'              // Arabic letter mark
            | '\u{180E}'        // Mongolian vowel separator
            | '\u{200B}'        // zero width space
            | '\u{200E}'
            | '\u{200F}'        // left-to-right and right-to-left marks
            | '\u{202A}'..='\u{202E}' // embeddings, pop, overrides
            | '\u{2060}'..='\u{2064}' // word joiner, invisible operators
            | '\u{2066}'..='\u{2069}' // isolates
            | '\u{FEFF}'        // zero width no-break space
            | '\u{FFF9}'..='\u{FFFB}' // interlinear annotation
    )
}

/// A control character, or one of the Unicode line and paragraph separators
/// that terminals and log viewers treat as a line break.
fn is_control_or_line_break(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

fn codepoint(c: char) -> String {
    format!("U+{:04X}", u32::from(c))
}

/// `value` quoted and escaped (so a control character in it is shown as an
/// escape, never written raw into a response or a log), shortened to its
/// first [`MAX_ECHOED_CHARS`] characters.
fn echoed(value: &str) -> String {
    if value.chars().count() <= MAX_ECHOED_CHARS {
        return format!("{value:?}");
    }
    let shown: String = value.chars().take(MAX_ECHOED_CHARS).collect();
    format!("{shown:?}…")
}

/// Refuse a control character, line break or invisible formatting character
/// anywhere in `text`. Use [`display_name`] for a name; this is for text that
/// is checked as it is, without trimming, such as a single-line label.
pub fn check_printable(field: &'static str, text: &str) -> Result<(), NameError> {
    for (index, c) in text.chars().enumerate() {
        if is_control_or_line_break(c) {
            return Err(NameError::ControlCharacter {
                field,
                position: index + 1,
                codepoint: codepoint(c),
            });
        }
        if is_invisible_formatting(c) {
            return Err(NameError::InvisibleCharacter {
                field,
                position: index + 1,
                codepoint: codepoint(c),
            });
        }
    }
    Ok(())
}

/// Refuse `value` when it is longer than `max_chars` characters.
pub fn check_length(field: &'static str, value: &str, max_chars: usize) -> Result<(), NameError> {
    let length = value.chars().count();
    if length > max_chars {
        return Err(NameError::TooLong {
            field,
            length,
            max: max_chars,
        });
    }
    Ok(())
}

/// The display name to store for `raw`: trimmed, non-empty, at most
/// `max_chars` characters, and free of control and invisible formatting
/// characters.
pub fn display_name(field: &'static str, raw: &str, max_chars: usize) -> Result<String, NameError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(NameError::Empty { field });
    }
    check_length(field, name, max_chars)?;
    check_printable(field, name)?;
    Ok(name.to_string())
}

/// The display name to store when an update sends `raw` for a record named
/// `current`. Sending back the current name, as a form that saves every field
/// does, keeps it as it is, so a record saved before these checks can still be
/// edited; any other value is checked with [`display_name`].
pub fn renamed_display_name(
    field: &'static str,
    raw: &str,
    current: &str,
    max_chars: usize,
) -> Result<String, NameError> {
    if raw == current || raw.trim() == current {
        return Ok(current.to_string());
    }
    display_name(field, raw, max_chars)
}

/// Which characters an environment variable name may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyShape {
    /// What a container runtime hands to the process unchanged: ASCII
    /// letters, digits, `_`, `.` and `-`, not starting with a digit. This is
    /// the rule Kubernetes has long applied to container environment
    /// variables, and it keeps names that images document, such as
    /// `discovery.type`.
    Container,
    /// A shell identifier: ASCII letters, digits and `_`, not starting with a
    /// digit.
    Identifier,
}

impl KeyShape {
    fn allows(self, c: char) -> bool {
        c.is_ascii_alphanumeric()
            || c == '_'
            || (self == KeyShape::Container && (c == '.' || c == '-'))
    }

    fn allowed(self) -> &'static str {
        match self {
            KeyShape::Container => "(allowed: A-Z, a-z, 0-9, _, ., -)",
            KeyShape::Identifier => "(allowed: A-Z, a-z, 0-9, _)",
        }
    }

    fn start_rule(self) -> &'static str {
        match self {
            KeyShape::Container => "it must start with a letter, an underscore, a dot or a hyphen",
            KeyShape::Identifier => "it must start with a letter or an underscore",
        }
    }
}

fn check_key_shape(field: &'static str, key: &str, shape: KeyShape) -> Result<(), NameError> {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return Err(NameError::Empty { field });
    };
    if key.len() > MAX_ENV_VAR_KEY_LEN {
        return Err(NameError::TooLong {
            field,
            length: key.len(),
            max: MAX_ENV_VAR_KEY_LEN,
        });
    }
    let refuse = |reason: String| NameError::InvalidEnvVarKey {
        field,
        key: echoed(key),
        reason,
    };
    if first.is_ascii_digit() || !shape.allows(first) {
        return Err(refuse(shape.start_rule().to_string()));
    }
    for (index, c) in chars.enumerate() {
        if !shape.allows(c) {
            return Err(refuse(invalid_key_character(index + 2, c, shape)));
        }
    }
    Ok(())
}

/// Refuse `key` unless it is an environment variable name as given: ASCII
/// letters, digits, `_`, `.` and `-`, not starting with a digit, at most
/// [`MAX_ENV_VAR_KEY_LEN`] bytes. Nothing is trimmed; [`env_var_key`] trims
/// first.
pub fn check_env_var_key(field: &'static str, key: &str) -> Result<(), NameError> {
    check_key_shape(field, key, KeyShape::Container)
}

/// Refuse `key` unless it is a shell identifier as given: ASCII letters,
/// digits and `_`, not starting with a digit, at most [`MAX_ENV_VAR_KEY_LEN`]
/// bytes. For names that are also interpolated by a shell or a Compose file,
/// such as secrets. Nothing is trimmed.
pub fn check_identifier_env_var_key(field: &'static str, key: &str) -> Result<(), NameError> {
    check_key_shape(field, key, KeyShape::Identifier)
}

/// Why a key was refused for the character at `position` (1-based). The
/// character is shown only when it falls inside the excerpt [`echoed`] keeps,
/// so the error never repeats more of the input than that; one that would
/// not show (whitespace, a control or formatting character) is named by its
/// code point.
fn invalid_key_character(position: usize, c: char, shape: KeyShape) -> String {
    let allowed = shape.allowed();
    if position > MAX_ECHOED_CHARS {
        return format!("invalid character at position {position} {allowed}");
    }
    if c.is_whitespace() || is_control_or_line_break(c) || is_invisible_formatting(c) {
        format!(
            "invalid character {} at position {position} {allowed}",
            codepoint(c)
        )
    } else {
        format!("invalid character '{c}' at position {position} {allowed}")
    }
}

/// The environment variable name to store for `raw`: trimmed, then checked
/// with [`check_env_var_key`].
pub fn env_var_key(field: &'static str, raw: &str) -> Result<String, NameError> {
    let key = raw.trim();
    check_env_var_key(field, key)?;
    Ok(key.to_string())
}

/// The shell identifier to store for `raw`: trimmed, then checked with
/// [`check_identifier_env_var_key`].
pub fn identifier_env_var_key(field: &'static str, raw: &str) -> Result<String, NameError> {
    let key = raw.trim();
    check_identifier_env_var_key(field, key)?;
    Ok(key.to_string())
}

/// The environment variable name to store when an update sends `raw` for a
/// variable named `current`: the current name as it is when unchanged, so a
/// variable saved before this check can still be edited (and then renamed),
/// otherwise [`env_var_key`].
pub fn renamed_env_var_key(
    field: &'static str,
    raw: &str,
    current: &str,
) -> Result<String, NameError> {
    if raw == current {
        return Ok(current.to_string());
    }
    env_var_key(field, raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_name_is_trimmed() {
        assert_eq!(
            display_name("name", "  Weekly signups \t", 100),
            Ok("Weekly signups".to_string())
        );
    }

    #[test]
    fn a_blank_display_name_is_refused() {
        for raw in ["", "   ", "\t\n "] {
            assert_eq!(
                display_name("name", raw, 100),
                Err(NameError::Empty { field: "name" }),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn a_display_name_over_the_limit_is_refused_by_characters_not_bytes() {
        // 100 two-byte characters fit a 100-character limit.
        let accented = "é".repeat(100);
        assert_eq!(display_name("name", &accented, 100), Ok(accented.clone()));
        let long = "a".repeat(101);
        assert_eq!(
            display_name("name", &long, 100),
            Err(NameError::TooLong {
                field: "name",
                length: 101,
                max: 100
            })
        );
    }

    #[test]
    fn control_characters_and_line_breaks_are_refused_with_their_position() {
        for (raw, position, codepoint) in [
            ("line1\nline2", 6, "U+000A"),
            ("tab\there", 4, "U+0009"),
            ("bell\u{7}", 5, "U+0007"),
            ("\u{1b}[2Jclear", 1, "U+001B"),
            ("nul\0", 4, "U+0000"),
            ("c1\u{85}next", 3, "U+0085"),
            ("para\u{2029}graph", 5, "U+2029"),
        ] {
            assert_eq!(
                display_name("name", raw, 100),
                Err(NameError::ControlCharacter {
                    field: "name",
                    position,
                    codepoint: codepoint.to_string(),
                }),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn bidi_controls_and_zero_width_characters_are_refused() {
        for c in [
            '\u{202E}', '\u{202A}', '\u{2066}', '\u{2069}', '\u{200E}', '\u{200F}', '\u{061C}',
            '\u{200B}', '\u{2060}', '\u{FEFF}',
        ] {
            let raw = format!("invoice{c}fdp.exe");
            let error = display_name("name", &raw, 100).unwrap_err();
            assert!(
                matches!(error, NameError::InvisibleCharacter { position: 8, .. }),
                "{raw:?}: {error:?}"
            );
        }
    }

    #[test]
    fn ordinary_unicode_names_are_accepted() {
        for raw in [
            "Café checkout",
            "注册漏斗",
            "مسار التسجيل",
            "Team 👩‍💻 board", // emoji with zero width joiners
            "می‌خواهم",       // Persian with a zero width non-joiner
            "<img src=x>",   // markup is the renderer's business
        ] {
            assert_eq!(
                display_name("name", raw, 100),
                Ok(raw.to_string()),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn an_error_names_the_field_and_the_character() {
        let error = display_name("funnel name", "a\u{202E}b", 100).unwrap_err();
        assert_eq!(error.field(), "funnel name");
        assert_eq!(
            error.to_string(),
            "funnel name contains the invisible formatting character U+202E at position 2; \
             characters that reorder or hide text are not allowed"
        );
    }

    #[test]
    fn valid_environment_variable_names_are_accepted_and_trimmed() {
        for key in [
            "DATABASE_URL",
            "_private",
            "a",
            "Mixed_Case_2",
            "discovery.type",
            "app.mode",
            "A-B",
            ".hidden",
        ] {
            assert_eq!(env_var_key("key", key), Ok(key.to_string()));
        }
        assert_eq!(env_var_key("key", "  API_URL "), Ok("API_URL".to_string()));
        let longest = "K".repeat(MAX_ENV_VAR_KEY_LEN);
        assert_eq!(env_var_key("key", &longest), Ok(longest.clone()));
    }

    #[test]
    fn invalid_environment_variable_names_are_refused() {
        assert_eq!(
            env_var_key("key", ""),
            Err(NameError::Empty { field: "key" })
        );
        assert_eq!(
            env_var_key("key", "   "),
            Err(NameError::Empty { field: "key" })
        );
        assert_eq!(
            env_var_key("key", &"K".repeat(MAX_ENV_VAR_KEY_LEN + 1)),
            Err(NameError::TooLong {
                field: "key",
                length: MAX_ENV_VAR_KEY_LEN + 1,
                max: MAX_ENV_VAR_KEY_LEN
            })
        );
        for key in [
            "1ABC",
            "A B",
            "A=B",
            "export API_URL",
            "A:B",
            "A/B",
            "CAFÉ",
            "A\nB",
        ] {
            let error = env_var_key("key", key).unwrap_err();
            assert!(
                matches!(error, NameError::InvalidEnvVarKey { .. }),
                "{key:?}: {error:?}"
            );
        }
    }

    #[test]
    fn an_environment_variable_error_escapes_and_locates_the_bad_character() {
        assert_eq!(
            env_var_key("key", "A=B").unwrap_err().to_string(),
            "key \"A=B\" is not a valid environment variable name: invalid character '=' at \
             position 2 (allowed: A-Z, a-z, 0-9, _, ., -)"
        );
        assert_eq!(
            env_var_key("key", "A\nB").unwrap_err().to_string(),
            "key \"A\\nB\" is not a valid environment variable name: invalid character \
             U+000A at position 2 (allowed: A-Z, a-z, 0-9, _, ., -)"
        );
        assert_eq!(
            env_var_key("key", "9LIVES").unwrap_err().to_string(),
            "key \"9LIVES\" is not a valid environment variable name: it must start with \
             a letter, an underscore, a dot or a hyphen"
        );
    }

    #[test]
    fn an_identifier_key_refuses_dots_and_hyphens() {
        assert_eq!(
            identifier_env_var_key("key", " API_URL "),
            Ok("API_URL".to_string())
        );
        for key in ["discovery.type", "A-B", ".hidden", "-x"] {
            let error = identifier_env_var_key("key", key).unwrap_err();
            assert!(
                matches!(error, NameError::InvalidEnvVarKey { .. }),
                "{key:?}: {error:?}"
            );
        }
        assert_eq!(
            check_identifier_env_var_key("key", "A.B")
                .unwrap_err()
                .to_string(),
            "key \"A.B\" is not a valid environment variable name: invalid character '.' at \
             position 2 (allowed: A-Z, a-z, 0-9, _)"
        );
        assert_eq!(
            check_identifier_env_var_key("key", "9LIVES")
                .unwrap_err()
                .to_string(),
            "key \"9LIVES\" is not a valid environment variable name: it must start with \
             a letter or an underscore"
        );
    }

    #[test]
    fn check_env_var_key_does_not_trim() {
        assert!(check_env_var_key("key", " API_URL").is_err());
        assert!(check_env_var_key("key", "API_URL").is_ok());
    }

    #[test]
    fn a_long_refused_key_is_shortened_in_the_error() {
        let key = format!("{}=", "A".repeat(200));
        let message = env_var_key("key", &key).unwrap_err().to_string();
        assert!(message.contains('…'), "{message}");
        assert!(!message.contains(&"A".repeat(65)), "{message}");
        // The refused character lies beyond the excerpt, so it is not quoted.
        assert!(!message.contains("'='"), "{message}");
        assert!(
            message.contains("invalid character at position 201"),
            "{message}"
        );
    }

    #[test]
    fn an_unchanged_name_saved_before_the_check_is_kept_on_update() {
        let legacy = "line1\nline2";
        assert_eq!(
            renamed_display_name("name", legacy, legacy, 100),
            Ok(legacy.to_string())
        );
        // Renaming it applies the rule, and a clean name is accepted.
        assert!(renamed_display_name("name", "other\nname", legacy, 100).is_err());
        assert_eq!(
            renamed_display_name("name", " Fixed ", legacy, 100),
            Ok("Fixed".to_string())
        );
        // Sending the current name with surrounding whitespace is no change.
        assert_eq!(
            renamed_display_name("name", " Weekly ", "Weekly", 100),
            Ok("Weekly".to_string())
        );
    }

    #[test]
    fn an_unchanged_key_saved_before_the_check_is_kept_on_update() {
        assert_eq!(
            renamed_env_var_key("key", "export API_URL", "export API_URL"),
            Ok("export API_URL".to_string())
        );
        assert!(renamed_env_var_key("key", "", "export API_URL").is_err());
        assert_eq!(
            renamed_env_var_key("key", "API_URL", "export API_URL"),
            Ok("API_URL".to_string())
        );
    }

    #[test]
    fn check_length_counts_characters() {
        assert_eq!(check_length("image_ref", &"a".repeat(500), 500), Ok(()));
        assert_eq!(
            check_length("image_ref", &"a".repeat(501), 500),
            Err(NameError::TooLong {
                field: "image_ref",
                length: 501,
                max: 500
            })
        );
    }
}
