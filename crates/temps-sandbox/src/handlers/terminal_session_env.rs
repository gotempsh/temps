// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Environment variables a terminal client hands to the program it starts.
//!
//! `temps run claude` launches a coding agent in a sandbox and needs to give
//! it the user's credential (`CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`,
//! …) without that credential becoming part of the sandbox. Sandbox `env`
//! set at create time is container environment: it is visible in `docker
//! inspect`, imported into every later shell, and outlives the session. A
//! query parameter would land in proxy and access logs.
//!
//! So a client that opts in with `?session_env=true` sends one text frame
//! before anything else:
//!
//! ```json
//! {"type":"env","vars":{"CLAUDE_CODE_OAUTH_TOKEN":"…"}}
//! ```
//!
//! and those variables reach only the process the tab starts. They are never
//! logged, stored or echoed back; errors name the offending *key*, never a
//! value. Reattaching to a running tab ignores them, as it ignores `cmd`.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::extract::ws::Message;
use futures::{Stream, StreamExt};
use serde::Deserialize;

/// How long the server waits for the `env` frame after the upgrade.
pub(crate) const SESSION_ENV_TIMEOUT: Duration = Duration::from_secs(10);

/// Most variables one session may set. A coding agent needs one or two.
pub(crate) const MAX_SESSION_ENV_VARS: usize = 32;

/// Longest accepted variable name.
pub(crate) const MAX_SESSION_ENV_KEY_BYTES: usize = 128;

/// Total size of all names and values together. Below the 64 KiB WebSocket
/// message cap, so a frame that passes the cap can still be refused here
/// with a message that says why.
pub(crate) const MAX_SESSION_ENV_TOTAL_BYTES: usize = 48 * 1024;

/// Variables the shell or the terminal agent owns. Overriding `PATH` or
/// `HOME` would break the login shell the agent CLIs depend on, and the
/// `__temps_import_*` names are the environment importer's scratch space.
const RESERVED_KEYS: [&str; 7] = ["TERM", "PATH", "HOME", "PWD", "OLDPWD", "SHLVL", "_"];

/// `PATH` the sandbox images give a terminal (matches the terminal agent's
/// own default, so a session with extra variables sees the same tools).
const SHELL_PATH: &str = "/home/temps/.local/bin:/home/temps/.bun/bin:/home/temps/.opencode/bin:/go/bin:/usr/local/go/bin:/usr/local/cargo/bin:/usr/local/bun/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, Deserialize)]
struct EnvFrame {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    vars: BTreeMap<String, String>,
}

/// Why a session's variables were refused. Rendered to the client as a
/// terminal `error` event; never contains a value.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum SessionEnvError {
    #[error("no session environment arrived within {seconds}s of connecting; send {{\"type\":\"env\",\"vars\":{{…}}}} first")]
    Timeout { seconds: u64 },
    #[error("the connection closed before the session environment arrived")]
    Closed,
    #[error("the first message must be a text frame {{\"type\":\"env\",\"vars\":{{…}}}}")]
    NotText,
    #[error("the session environment frame is not valid JSON of the form {{\"type\":\"env\",\"vars\":{{…}}}}: {category} error at line {line}, column {column}")]
    Malformed {
        /// serde's error class only: its full message can quote the input,
        /// which may be a credential sent in the wrong shape.
        category: &'static str,
        line: usize,
        column: usize,
    },
    #[error("expected a message of type \"env\" first, got \"{kind}\"")]
    WrongType { kind: String },
    #[error("too many session variables: {count} (at most {max})")]
    TooMany { count: usize, max: usize },
    #[error("session variable name '{key}' is invalid: use letters, digits and '_', not starting with a digit, at most {max} characters")]
    InvalidKey { key: String, max: usize },
    #[error("session variable '{key}' is managed by the terminal and cannot be set")]
    ReservedKey { key: String },
    #[error("session variable '{key}' contains a NUL byte")]
    NulInValue { key: String },
    #[error("session variables total {bytes} bytes (at most {max})")]
    TooLarge { bytes: usize, max: usize },
}

/// Wait for and validate the client's `env` frame.
///
/// Pings and pongs before it are skipped; anything else is an error, so a
/// client that forgot to send the frame fails loudly instead of starting the
/// agent without its credential.
pub(crate) async fn receive_session_env<S>(
    rx: &mut S,
    timeout: Duration,
) -> Result<Vec<(String, String)>, SessionEnvError>
where
    S: Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    let wait = async {
        loop {
            match rx.next().await {
                Some(Ok(Message::Text(text))) => return parse_session_env(&text),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Binary(_))) => return Err(SessionEnvError::NotText),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                    return Err(SessionEnvError::Closed)
                }
            }
        }
    };
    tokio::time::timeout(timeout, wait)
        .await
        .unwrap_or(Err(SessionEnvError::Timeout {
            seconds: timeout.as_secs(),
        }))
}

/// Parse and validate one `env` frame.
pub(crate) fn parse_session_env(text: &str) -> Result<Vec<(String, String)>, SessionEnvError> {
    let frame: EnvFrame = serde_json::from_str(text).map_err(|e| SessionEnvError::Malformed {
        category: match e.classify() {
            serde_json::error::Category::Io => "read",
            serde_json::error::Category::Syntax => "syntax",
            serde_json::error::Category::Data => "shape",
            serde_json::error::Category::Eof => "truncated input",
        },
        line: e.line(),
        column: e.column(),
    })?;
    if frame.kind != "env" {
        return Err(SessionEnvError::WrongType { kind: frame.kind });
    }
    if frame.vars.len() > MAX_SESSION_ENV_VARS {
        return Err(SessionEnvError::TooMany {
            count: frame.vars.len(),
            max: MAX_SESSION_ENV_VARS,
        });
    }
    let mut total = 0usize;
    for (key, value) in &frame.vars {
        if !valid_key(key) {
            return Err(SessionEnvError::InvalidKey {
                key: printable_key(key),
                max: MAX_SESSION_ENV_KEY_BYTES,
            });
        }
        if RESERVED_KEYS.contains(&key.as_str()) || key.starts_with("__temps_import_") {
            return Err(SessionEnvError::ReservedKey { key: key.clone() });
        }
        if value.contains('\0') {
            return Err(SessionEnvError::NulInValue { key: key.clone() });
        }
        total += key.len() + value.len();
    }
    if total > MAX_SESSION_ENV_TOTAL_BYTES {
        return Err(SessionEnvError::TooLarge {
            bytes: total,
            max: MAX_SESSION_ENV_TOTAL_BYTES,
        });
    }
    Ok(frame.vars.into_iter().collect())
}

/// The full environment for a tab started with session variables.
///
/// Current terminal agents layer this over the sandbox's own environment
/// (egress proxy, owner-set variables). Agents in images built before that
/// replace their environment with it instead, so the defaults they would
/// have applied (`HOME`, `TERM`, `PATH`, no git prompts) are restated here;
/// on Docker the shell wrapper then re-imports the container's variables
/// without overriding any already set, so session values win either way.
/// A microVM running such an older agent has no import, and its shell gets
/// only this set until its image is rebuilt.
pub(crate) fn session_shell_env(extra: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut env = vec![
        ("HOME".to_string(), "/home/temps".to_string()),
        ("TERM".to_string(), "xterm-256color".to_string()),
        ("PATH".to_string(), SHELL_PATH.to_string()),
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
    ];
    env.retain(|(k, _)| !extra.iter().any(|(ek, _)| ek == k));
    env.extend(extra);
    env
}

fn valid_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    key.len() <= MAX_SESSION_ENV_KEY_BYTES
        && (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A rejected key is echoed back in the error, so keep it short and free of
/// control characters (it may be garbage, and it ends up in a terminal).
fn printable_key(key: &str) -> String {
    key.chars()
        .take(MAX_SESSION_ENV_KEY_BYTES)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    fn frame(vars: &[(&str, &str)]) -> String {
        let vars: BTreeMap<&str, &str> = vars.iter().copied().collect();
        serde_json::json!({ "type": "env", "vars": vars }).to_string()
    }

    #[test]
    fn accepts_a_credential_and_keeps_its_value_exact() {
        let vars = parse_session_env(&frame(&[
            ("CLAUDE_CODE_OAUTH_TOKEN", "tok=with spaces'and\"quotes\n"),
            ("ANTHROPIC_API_KEY", "sk-test"),
        ]))
        .unwrap();
        assert_eq!(
            vars,
            vec![
                ("ANTHROPIC_API_KEY".to_string(), "sk-test".to_string()),
                (
                    "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
                    "tok=with spaces'and\"quotes\n".to_string()
                ),
            ]
        );
    }

    #[test]
    fn an_empty_vars_object_is_allowed() {
        assert_eq!(parse_session_env(r#"{"type":"env","vars":{}}"#), Ok(vec![]));
        assert_eq!(parse_session_env(r#"{"type":"env"}"#), Ok(vec![]));
    }

    #[test]
    fn refuses_shell_owned_and_importer_names() {
        for key in ["PATH", "HOME", "TERM", "_", "__temps_import_kv"] {
            assert_eq!(
                parse_session_env(&frame(&[(key, "x")])),
                Err(SessionEnvError::ReservedKey {
                    key: key.to_string()
                }),
                "{key}"
            );
        }
    }

    #[test]
    fn refuses_invalid_names_without_echoing_control_characters() {
        for key in ["", "1ABC", "A-B", "A B", "A=B"] {
            assert!(
                matches!(
                    parse_session_env(&frame(&[(key, "x")])),
                    Err(SessionEnvError::InvalidKey { .. })
                ),
                "{key:?}"
            );
        }
        let err = parse_session_env(&frame(&[("A\nB", "x")])).unwrap_err();
        assert_eq!(
            err,
            SessionEnvError::InvalidKey {
                key: "A?B".to_string(),
                max: MAX_SESSION_ENV_KEY_BYTES
            }
        );
        let long = "A".repeat(MAX_SESSION_ENV_KEY_BYTES + 1);
        assert!(matches!(
            parse_session_env(&frame(&[(&long, "x")])),
            Err(SessionEnvError::InvalidKey { .. })
        ));
    }

    #[test]
    fn error_messages_never_contain_the_value() {
        let secret = "sk-very-secret-value";
        let cases = [
            frame(&[("BAD-KEY", secret)]),
            frame(&[("PATH", secret)]),
            serde_json::json!({"type":"env","vars":{"K": format!("{secret}\u{0}")}}).to_string(),
            // The wrong shape: serde's own message would quote the string.
            serde_json::json!({"type":"env","vars": secret}).to_string(),
            serde_json::json!({"type":"env","vars":{"K": [secret]}}).to_string(),
        ];
        for case in cases {
            let err = parse_session_env(&case).unwrap_err().to_string();
            assert!(!err.contains(secret), "{err}");
        }
    }

    #[test]
    fn refuses_nul_bytes_in_values() {
        let text = serde_json::json!({"type":"env","vars":{"K":"a\u{0}b"}}).to_string();
        assert_eq!(
            parse_session_env(&text),
            Err(SessionEnvError::NulInValue {
                key: "K".to_string()
            })
        );
    }

    #[test]
    fn enforces_count_and_size_bounds_at_the_edges() {
        let at_cap: Vec<(String, String)> = (0..MAX_SESSION_ENV_VARS)
            .map(|i| (format!("V{i}"), "x".to_string()))
            .collect();
        let refs: Vec<(&str, &str)> = at_cap
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            parse_session_env(&frame(&refs)).unwrap().len(),
            MAX_SESSION_ENV_VARS
        );

        let over: Vec<(String, String)> = (0..=MAX_SESSION_ENV_VARS)
            .map(|i| (format!("V{i}"), "x".to_string()))
            .collect();
        let refs: Vec<(&str, &str)> = over.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            parse_session_env(&frame(&refs)),
            Err(SessionEnvError::TooMany {
                count: MAX_SESSION_ENV_VARS + 1,
                max: MAX_SESSION_ENV_VARS
            })
        );

        let fits = "x".repeat(MAX_SESSION_ENV_TOTAL_BYTES - 1);
        assert!(parse_session_env(&frame(&[("K", &fits)])).is_ok());
        let big = "x".repeat(MAX_SESSION_ENV_TOTAL_BYTES);
        assert_eq!(
            parse_session_env(&frame(&[("K", &big)])),
            Err(SessionEnvError::TooLarge {
                bytes: MAX_SESSION_ENV_TOTAL_BYTES + 1,
                max: MAX_SESSION_ENV_TOTAL_BYTES
            })
        );
    }

    #[test]
    fn refuses_other_message_types_and_garbage() {
        assert_eq!(
            parse_session_env(r#"{"type":"resize","cols":80,"rows":24}"#),
            Err(SessionEnvError::WrongType {
                kind: "resize".to_string()
            })
        );
        assert!(matches!(
            parse_session_env("not json"),
            Err(SessionEnvError::Malformed { .. })
        ));
        assert!(matches!(
            parse_session_env(r#"{"type":"env","vars":{"K":1}}"#),
            Err(SessionEnvError::Malformed { .. })
        ));
    }

    #[test]
    fn session_values_override_the_defaults_they_do_not_reserve() {
        let env = session_shell_env(vec![
            ("GIT_TERMINAL_PROMPT".to_string(), "1".to_string()),
            ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "t".to_string()),
        ]);
        let get = |k: &str| {
            env.iter()
                .filter(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(get("GIT_TERMINAL_PROMPT"), vec!["1"]);
        assert_eq!(get("CLAUDE_CODE_OAUTH_TOKEN"), vec!["t"]);
        assert_eq!(get("HOME"), vec!["/home/temps"]);
        assert_eq!(get("TERM"), vec!["xterm-256color"]);
        assert_eq!(get("PATH"), vec![SHELL_PATH]);
    }

    #[tokio::test]
    async fn receive_skips_pings_then_reads_the_env_frame() {
        let mut rx = stream::iter(vec![
            Ok(Message::Ping(Vec::new().into())),
            Ok(Message::Text(frame(&[("K", "v")]).into())),
        ]);
        assert_eq!(
            receive_session_env(&mut rx, Duration::from_secs(1)).await,
            Ok(vec![("K".to_string(), "v".to_string())])
        );
    }

    #[tokio::test]
    async fn receive_fails_on_binary_close_and_silence() {
        let mut rx = stream::iter(vec![Ok(Message::Binary(vec![1u8].into()))]);
        assert_eq!(
            receive_session_env(&mut rx, Duration::from_secs(1)).await,
            Err(SessionEnvError::NotText)
        );

        let mut rx = stream::iter(Vec::<Result<Message, axum::Error>>::new());
        assert_eq!(
            receive_session_env(&mut rx, Duration::from_secs(1)).await,
            Err(SessionEnvError::Closed)
        );

        let mut rx = stream::pending::<Result<Message, axum::Error>>();
        assert_eq!(
            receive_session_env(&mut rx, Duration::from_millis(20)).await,
            Err(SessionEnvError::Timeout { seconds: 0 })
        );
    }
}
