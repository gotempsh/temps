// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Parse a registry's `WWW-Authenticate` challenge.
//!
//! A registry answers an unauthenticated request with either
//! `Bearer realm="…",service="…",scope="…"` (exchange a token at the realm)
//! or `Basic realm="…"` (send the credentials with the request). One header
//! field may carry several challenges, separated by commas like the
//! parameters of each.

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

/// Every challenge one header value carries that this client can answer, in
/// the order the registry wrote them.
pub(crate) fn parse_all(header: &str) -> Vec<Challenge> {
    if header.len() > MAX_CHALLENGE_LENGTH {
        return Vec::new();
    }
    challenges_in(header)
        .into_iter()
        .filter_map(parse)
        .collect()
}

/// Cut a header value into its challenges. A comma separates parameters as
/// well as challenges, so a challenge starts where a comma is followed by a
/// scheme: a word before a parameter name (`Basic realm=…`), or a word alone.
/// A comma inside a quoted value separates nothing.
fn challenges_in(header: &str) -> Vec<&str> {
    let mut starts = Vec::new();
    let mut segment_start = 0;
    let mut quoted = false;
    let mut escaped = false;
    let consider = |from: usize, to: usize, starts: &mut Vec<usize>| {
        let segment = &header[from..to];
        let name = segment.split(['=', '"']).next().unwrap_or_default().trim();
        let opens =
            !name.is_empty() && (name.contains(char::is_whitespace) || name == segment.trim());
        if opens || (starts.is_empty() && !segment.trim().is_empty()) {
            starts.push(from);
        }
    };
    for (index, character) in header.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted {
            match character {
                '\\' => escaped = true,
                '"' => quoted = false,
                _ => {}
            }
        } else if character == '"' {
            quoted = true;
        } else if character == ',' {
            consider(segment_start, index, &mut starts);
            segment_start = index + 1;
        }
    }
    consider(segment_start, header.len(), &mut starts);

    let ends = starts.iter().skip(1).copied().chain([header.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(start, end)| header[*start..end].trim_matches([' ', '\t', ',']))
        .collect()
}

/// The challenge a single challenge's text carries, or `None` when it is not
/// one this client can answer.
fn parse(header: &str) -> Option<Challenge> {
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
        assert_eq!(parse_all(&oversized), Vec::new());
    }

    fn bearer(realm: &str, service: Option<&str>) -> Challenge {
        Challenge::Bearer {
            realm: realm.to_string(),
            service: service.map(str::to_string),
        }
    }

    #[test]
    fn one_field_may_carry_several_challenges() {
        assert_eq!(
            parse_all(r#"Bearer realm="https://auth.example/token", Basic realm="Registry""#),
            vec![bearer("https://auth.example/token", None), Challenge::Basic]
        );
        assert_eq!(
            parse_all(
                r#"Basic realm="Registry", Bearer realm="https://auth.example/token",service="registry.example", Negotiate"#
            ),
            vec![
                Challenge::Basic,
                bearer("https://auth.example/token", Some("registry.example")),
            ]
        );
        assert_eq!(
            parse_all(
                r#"Negotiate, NTLM, Bearer service=registry , realm = "https://r.example/t""#
            ),
            vec![bearer("https://r.example/t", Some("registry"))]
        );
        assert_eq!(
            parse_all(r#"BASIC, Bearer realm="https://r.example/t","#),
            vec![Challenge::Basic, bearer("https://r.example/t", None)]
        );
    }

    #[test]
    fn a_scheme_inside_a_quoted_value_starts_nothing() {
        assert_eq!(
            parse_all(
                r#"Bearer realm="https://r.example/t",scope="a, Basic realm=\"x\", b",service=registry"#
            ),
            vec![bearer("https://r.example/t", Some("registry"))]
        );
        // A quote that never closes takes the rest of the field with it.
        assert_eq!(
            parse_all(r#"Bearer realm="https://r.example/t, Basic realm="Registry""#),
            Vec::new()
        );
    }

    #[test]
    fn a_single_challenge_reads_as_before() {
        for (header, expected) in [
            (
                r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#,
                vec![bearer(
                    "https://auth.docker.io/token",
                    Some("registry.docker.io"),
                )],
            ),
            (r#"Basic realm="Registry""#, vec![Challenge::Basic]),
            ("BASIC", vec![Challenge::Basic]),
            ("", Vec::new()),
            ("  ,  ", Vec::new()),
            ("Negotiate", Vec::new()),
            (r#"Bearer service="x""#, Vec::new()),
        ] {
            assert_eq!(parse_all(header), expected, "{header:?}");
        }
    }
}
