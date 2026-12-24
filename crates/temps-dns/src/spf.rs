// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! SPF policies compared the way a receiver reads them (RFC 7208).
//!
//! Adding a record and checking the live one share these rules, so setup
//! never calls a policy "in place" that verification would not accept.

/// Whether `text`, the content of one TXT value, is an SPF policy. The
/// version must come first and end at a space (§4.5), so quotes or spaces
/// before it make the value something else.
pub fn is_policy(text: &str) -> bool {
    text.split(' ')
        .next()
        .is_some_and(|version| version.eq_ignore_ascii_case("v=spf1"))
}

/// Whether `texts`, every TXT value at one name, authorize what `wanted`
/// does: they hold exactly one SPF policy (with two, a receiver uses
/// neither), and it has every term of `wanted`.
pub fn authorizes<'a>(texts: impl IntoIterator<Item = &'a str>, wanted: &str) -> bool {
    let mut policies = texts.into_iter().filter(|text| is_policy(text));
    match (policies.next(), policies.next()) {
        (Some(only), None) => missing_terms(wanted, only).is_empty(),
        _ => false,
    }
}

/// The terms of the policy `wanted`, other than its `all`, that a receiver
/// reading the policy `present` would not apply, as `wanted` spells them.
pub fn missing_terms(wanted: &str, present: &str) -> Vec<String> {
    let present = applied_terms(present);
    applied_terms(wanted)
        .into_iter()
        .filter(|term| {
            // Terms are tried in order and the first match decides, so a
            // later copy with another qualifier is never reached.
            present
                .iter()
                .find(|other| other.key == term.key)
                .is_none_or(|other| other.qualifier != term.qualifier)
        })
        .map(|term| term.text.to_string())
        .collect()
}

struct Term<'a> {
    text: &'a str,
    /// `+` when none is written (§4.6.2).
    qualifier: char,
    /// The term without its qualifier. Mechanism and domain names ignore
    /// case, and a domain may end in the root dot.
    key: String,
}

/// The terms of `policy` that are applied: those before its first `all`,
/// which matches every sender (§5.1). `redirect` does nothing in a policy
/// that has an `all`.
fn applied_terms(policy: &str) -> Vec<Term<'_>> {
    let mut terms = Vec::new();
    for text in policy.split(' ').filter(|term| !term.is_empty()).skip(1) {
        let (qualifier, name) = match text.chars().next() {
            Some(sign @ ('+' | '-' | '~' | '?')) => (sign, &text[1..]),
            _ => ('+', text),
        };
        let key = name.trim_end_matches('.').to_ascii_lowercase();
        if key == "all" {
            terms.retain(|term: &Term<'_>| !term.key.starts_with("redirect="));
            break;
        }
        terms.push(Term {
            text,
            qualifier,
            key,
        });
    }
    terms
}

#[cfg(test)]
mod tests {
    use super::*;

    const WANTED: &str = "v=spf1 include:mail.example.net ~all";

    #[test]
    fn only_a_value_that_starts_with_the_version_is_a_policy() {
        for policy in ["v=spf1", "v=spf1 -all", "V=SPF1 mx -all"] {
            assert!(is_policy(policy), "{policy}");
        }
        for other in [
            "",
            " v=spf1 -all",
            "\"v=spf1 -all\"",
            "v=spf10 -all",
            "v=spf1\t-all",
            "v=DMARC1; p=none",
        ] {
            assert!(!is_policy(other), "{other}");
        }
    }

    #[test]
    fn terms_are_compared_as_a_receiver_reads_them() {
        for present in [
            WANTED,
            "v=spf1 include:MAIL.Example.NET -all",
            "V=spf1 mx +include:mail.example.net ~all",
            "v=spf1  ip4:203.0.113.0/24  INCLUDE:mail.example.net.  ?all",
            "v=spf1 include:mail.example.net redirect=_spf.example.org",
        ] {
            assert!(authorizes([present], WANTED), "{present}");
        }
        assert!(authorizes(
            ["v=spf1 include:mail.example.net ~all"],
            "v=spf1 +include:mail.example.net ~all"
        ));
    }

    #[test]
    fn a_term_that_is_never_applied_is_missing() {
        for present in [
            "v=spf1 mx ~all",
            "v=spf1 -all include:mail.example.net",
            "v=spf1 +ALL include:mail.example.net ~all",
            "v=spf1 -include:mail.example.net ~all",
            "v=spf1 -include:mail.example.net include:mail.example.net ~all",
            "v=spf1 include:mail.example.net.attacker.test ~all",
            "v=spf1 exp=include:mail.example.net ~all",
        ] {
            assert_eq!(
                missing_terms(WANTED, present),
                ["include:mail.example.net"],
                "{present}"
            );
        }
        // `redirect` is ignored wherever the policy also has an `all`.
        assert_eq!(
            missing_terms(
                "v=spf1 redirect=_spf.example.net",
                "v=spf1 redirect=_spf.example.net -all"
            ),
            ["redirect=_spf.example.net"]
        );
    }

    #[test]
    fn a_name_with_two_policies_or_none_authorizes_nobody() {
        assert!(authorizes(["site-verification=abc123", WANTED], WANTED));
        assert!(!authorizes([WANTED, "v=spf1 mx -all"], WANTED));
        assert!(!authorizes(["site-verification=abc123"], WANTED));
        assert!(!authorizes([], WANTED));
    }
}
