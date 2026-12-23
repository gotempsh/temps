// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Parse a registry's `WWW-Authenticate` challenge.
//!
//! A registry answers an unauthenticated request with either
//! `Bearer realm="…",service="…",scope="…"` (exchange a token at the realm)
//! or `Basic realm="…"` (send the credentials with the request).

/// Longest challenge header read. Real ones are a few hundred bytes.
const MAX_CHALLENGE_LENGTH: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Challenge {
    Bearer {
        realm: String,
        service: Option<String>,
    },
    Basic,
}

/// The challenge one header value carries, or `None` when it is not one this
/// client can answer.
pub(crate) fn parse(header: &str) -> Option<Challenge> {
    if header.len() > MAX_CHALLENGE_LENGTH {
        return None;
    }
    let header = header.trim();
    let (scheme, parameters) = match header.split_once(char::is_whitespace) {
        Some((scheme, parameters)) => (scheme, parameters),
        None => (header, ""),
    };
    if scheme.eq_ignore_ascii_case("basic") {
        return Some(Challenge::Basic);
    }
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }

    let mut realm = None;
    let mut service = None;
    for (name, value) in parameters_of(parameters)? {
        if name.eq_ignore_ascii_case("realm") {
            realm = Some(value);
        } else if name.eq_ignore_ascii_case("service") {
            service = Some(value);
        }
        // `scope` is ignored on purpose: this client asks for pull on the
        // repository it is scanning, whatever the registry suggests.
    }
    Some(Challenge::Bearer {
        realm: realm.filter(|realm| !realm.is_empty())?,
        service: service.filter(|service| !service.is_empty()),
    })
}

/// Split `a="x, y",b=z` into pairs. A quoted value may hold commas and
/// backslash escapes. `None` when the text is not a parameter list.
fn parameters_of(input: &str) -> Option<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    let mut rest = input.trim_start_matches([' ', '\t', ',']);
    while !rest.is_empty() {
        let (name, after_name) = rest.split_once('=')?;
        let name = name.trim();
        if name.is_empty() || name.contains(char::is_whitespace) {
            return None;
        }
        let after_name = after_name.trim_start();
        let (value, remainder) = match after_name.strip_prefix('"') {
            Some(quoted) => {
                let mut value = String::new();
                let mut characters = quoted.char_indices();
                let mut end = None;
                while let Some((index, character)) = characters.next() {
                    match character {
                        '\\' => value.push(characters.next()?.1),
                        '"' => {
                            end = Some(index + 1);
                            break;
                        }
                        other => value.push(other),
                    }
                }
                (value, &quoted[end?..])
            }
            None => match after_name.split_once(',') {
                Some((value, remainder)) => (value.trim().to_string(), remainder),
                None => (after_name.trim().to_string(), ""),
            },
        };
        pairs.push((name.to_string(), value));
        rest = remainder.trim_start_matches([' ', '\t', ',']);
    }
    Some(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bearer_challenge_yields_its_realm_and_service() {
        assert_eq!(
            parse(
                r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#
            ),
            Some(Challenge::Bearer {
                realm: "https://auth.docker.io/token".to_string(),
                service: Some("registry.docker.io".to_string()),
            })
        );
    }

    #[test]
    fn a_quoted_value_may_hold_commas_and_escapes() {
        assert_eq!(
            parse(
                r#"bearer scope="repository:a/b:pull,push", realm="https://r.example/t?a=\"b\"" , service=registry"#
            ),
            Some(Challenge::Bearer {
                realm: r#"https://r.example/t?a="b""#.to_string(),
                service: Some("registry".to_string()),
            })
        );
    }

    #[test]
    fn a_bearer_challenge_without_a_service_is_still_usable() {
        assert_eq!(
            parse(r#"Bearer realm="https://r.example/token""#),
            Some(Challenge::Bearer {
                realm: "https://r.example/token".to_string(),
                service: None,
            })
        );
    }

    #[test]
    fn basic_is_recognised_in_any_case() {
        assert_eq!(parse(r#"Basic realm="Registry""#), Some(Challenge::Basic));
        assert_eq!(parse("BASIC"), Some(Challenge::Basic));
    }

    #[test]
    fn what_cannot_be_answered_is_not_a_challenge() {
        for header in [
            "",
            "Negotiate",
            "Bearer",
            r#"Bearer service="x""#,
            r#"Bearer realm="""#,
            r#"Bearer realm="https://r.example/token"#,
            "Bearer realm",
            r#"Bearer realm="a\"#,
        ] {
            assert_eq!(parse(header), None, "{header:?}");
        }
        let oversized = format!(r#"Bearer realm="https://r.example/{}""#, "a".repeat(9000));
        assert_eq!(parse(&oversized), None);
    }
}
