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
/// neither), it is valid, and it has every term of `wanted`.
pub fn authorizes<'a>(texts: impl IntoIterator<Item = &'a str>, wanted: &str) -> bool {
    let mut policies = texts.into_iter().filter(|text| is_policy(text));
    match (policies.next(), policies.next()) {
        (Some(only), None) => {
            invalid_term(only).is_none() && missing_terms(wanted, only).is_empty()
        }
        _ => false,
    }
}

/// The first term of `policy` that makes it invalid, if any: receivers answer
/// a syntax error anywhere in a policy with `permerror` and use none of it
/// (§4.6).
pub fn invalid_term(policy: &str) -> Option<&str> {
    let (mut redirects, mut explanations) = (0, 0);
    policy
        .split(' ')
        .filter(|term| !term.is_empty())
        .skip(1)
        .find(|term| {
            let Some((name, value)) = modifier(term) else {
                return !is_mechanism(split_qualifier(term).1);
            };
            // These two may appear once (§6). Any other name is ignored, but
            // not a value that breaks the syntax.
            let seen = match name.to_ascii_lowercase().as_str() {
                "redirect" => &mut redirects,
                "exp" => &mut explanations,
                _ => return after_macros(value).is_none(),
            };
            *seen += 1;
            *seen > 1 || !is_domain(value)
        })
}

/// `term` as a `name=value` modifier (§4.6.1). A `=` after a `:` or `/`
/// belongs to a mechanism's argument.
fn modifier(term: &str) -> Option<(&str, &str)> {
    let (name, value) = term.split_once('=')?;
    let named = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    named.then_some((name, value))
}

/// Whether `term`, without its qualifier, is one of the mechanisms of §5 with
/// an argument of the right kind.
fn is_mechanism(term: &str) -> bool {
    let end = term.find([':', '/']).unwrap_or(term.len());
    let (name, argument) = term.split_at(end);
    let domain = argument.strip_prefix(':');
    let has_domain = domain.is_some_and(is_domain);
    match name.to_ascii_lowercase().as_str() {
        "all" => argument.is_empty(),
        "include" | "exists" => has_domain,
        "ptr" => argument.is_empty() || has_domain,
        "a" | "mx" => {
            let Some(domain) = domain else {
                return has_valid_prefixes(argument);
            };
            // A domain may hold a `/`, in a macro or not, but its end cannot:
            // the prefixes start at the first one after its last dot.
            let Some(tail) = after_macros(domain) else {
                return false;
            };
            let label = domain.len() - tail.len() + tail.rfind('.').map_or(0, |dot| dot + 1);
            let end = domain[label..]
                .find('/')
                .map_or(domain.len(), |at| label + at);
            is_domain(&domain[..end]) && has_valid_prefixes(&domain[end..])
        }
        "ip4" => domain.is_some_and(|net| network::<std::net::Ipv4Addr>(net, 32).is_some()),
        "ip6" => domain.is_some_and(|net| network::<std::net::Ipv6Addr>(net, 128).is_some()),
        _ => false,
    }
}

/// Whether `text` is a domain as a term may write it (§7.1): it ends in a macro,
/// whose expansion is not known here, or in a dot and a top-level label.
fn is_domain(text: &str) -> bool {
    match after_macros(text) {
        None => false,
        Some("") => !text.is_empty(),
        Some(tail) => tail
            .strip_suffix('.')
            .unwrap_or(tail)
            .rsplit_once('.')
            .is_some_and(|(_, label)| is_top_label(label)),
    }
}

/// Whether `label` can be a top-level label (§7.1): letters, digits and inner
/// hyphens, and not digits alone.
fn is_top_label(label: &str) -> bool {
    label
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label.bytes().any(|b| !b.is_ascii_digit())
}

/// What follows the last macro of `text`, all of it when there is none, or
/// `None` when it is not a macro string (§7.1): a `%` that starts no macro, or
/// a character that is not visible ASCII.
fn after_macros(text: &str) -> Option<&str> {
    if !text.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let mut rest = text;
    while let Some(at) = rest.find('%') {
        let escape = &rest[at + 1..];
        rest = match escape.strip_prefix(['%', '_', '-']) {
            Some(after) => after,
            None => {
                let (expansion, after) = escape.strip_prefix('{')?.split_once('}')?;
                is_macro(expansion).then_some(after)?
            }
        };
    }
    Some(rest)
}

/// Whether `text` is what a macro holds between its braces: a letter, how many
/// labels to keep, `r` to reverse them, and the delimiters. The letters `c`,
/// `r` and `t` are for the text of an explanation, never for a domain.
fn is_macro(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(|c: char| "slodiphv".contains(c.to_ascii_lowercase()))
    else {
        return false;
    };
    let after_count = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let count = &rest[..rest.len() - after_count.len()];
    let delimiters = after_count.strip_prefix(['r', 'R']).unwrap_or(after_count);
    (count.is_empty() || count.bytes().any(|digit| digit != b'0'))
        && delimiters.chars().all(|c| ".-+,/_=".contains(c))
}

/// Whether `text` is the optional `/ip4-length` and `//ip6-length` that may end
/// an `a` or `mx` (§5.3).
fn has_valid_prefixes(text: &str) -> bool {
    let (ip4, ip6) = match text.find("//") {
        Some(at) => (&text[..at], Some(&text[at + 2..])),
        None => (text, None),
    };
    (ip4.is_empty() || ip4.strip_prefix('/').and_then(|n| prefix(n, 32)).is_some())
        && ip6.is_none_or(|n| prefix(n, 128).is_some())
}

fn prefix(text: &str, max: u8) -> Option<u8> {
    let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    digits
        .then(|| text.parse().ok())
        .flatten()
        .filter(|length| *length <= max)
}

/// The prefix length of the network `text`, an address alone being `max` long.
fn network<A: std::str::FromStr>(text: &str, max: u8) -> Option<u8> {
    let (address, length) = match text.split_once('/') {
        Some((address, length)) => (address, prefix(length, max)?),
        None => (text, max),
    };
    address.parse::<A>().ok().map(|_| length)
}

/// Whether `mechanism` matches every address of a family, so that nothing
/// after it is reached by a sender of that family.
fn matches_whole_family(mechanism: &str) -> bool {
    mechanism.split_once(':').is_some_and(|(name, net)| {
        (name.eq_ignore_ascii_case("ip4") && network::<std::net::Ipv4Addr>(net, 32) == Some(0))
            || (name.eq_ignore_ascii_case("ip6")
                && network::<std::net::Ipv6Addr>(net, 128) == Some(0))
    })
}

/// A term's qualifier, `+` when none is written (§4.6.2), and the rest.
fn split_qualifier(term: &str) -> (char, &str) {
    match term.chars().next() {
        Some(sign @ ('+' | '-' | '~' | '?')) => (sign, &term[1..]),
        _ => ('+', term),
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
    qualifier: char,
    /// The term without its qualifier. Mechanism and domain names ignore
    /// case, and a domain may end in the root dot.
    key: String,
}

/// The terms of `policy` that are applied: those before its first `all`,
/// which matches every sender (§5.1). `redirect` does nothing in a policy
/// that has an `all`. A term that refuses a whole address family ends the
/// list too: senders of that family never get past it. So does the eleventh
/// term that needs a DNS lookup, where receivers give up (§4.6.4); the lookups
/// inside an included policy are not known here.
fn applied_terms(policy: &str) -> Vec<Term<'_>> {
    const MAX_LOOKUPS: usize = 10;
    let mut lookups = 0;
    let mut terms = Vec::new();
    for text in policy.split(' ').filter(|term| !term.is_empty()).skip(1) {
        let (qualifier, name) = split_qualifier(text);
        let key = name.trim_end_matches('.').to_ascii_lowercase();
        if key == "all" {
            terms.retain(|term: &Term<'_>| !term.key.starts_with("redirect="));
            break;
        }
        let mechanism = key.split([':', '/']).next().unwrap_or_default();
        if matches!(mechanism, "include" | "a" | "mx" | "ptr" | "exists") {
            lookups += 1;
            if lookups > MAX_LOOKUPS {
                break;
            }
        }
        terms.push(Term {
            text,
            qualifier,
            key,
        });
        if qualifier != '+' && matches_whole_family(name) {
            break;
        }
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
            // These leave the include within reach.
            "v=spf1 -ip4:192.0.2.0/24 include:mail.example.net ~all",
            "v=spf1 include:mail.example.net -ip4:0.0.0.0/0 -all",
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
            "v=spf1 -ip4:0.0.0.0/0 include:mail.example.net ~all",
            "v=spf1 ~ip6:::/0 include:mail.example.net ~all",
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

    /// Receivers stop with an error at the eleventh term that needs a lookup.
    #[test]
    fn a_term_past_the_lookup_limit_is_missing() {
        let policy = |lookups: usize| {
            let hosts: String = (0..lookups)
                .map(|n| format!("a:h{n}.example.org "))
                .collect();
            format!("v=spf1 ip4:192.0.2.1 {hosts}include:mail.example.net ~all")
        };
        assert!(authorizes([policy(9).as_str()], WANTED));
        assert!(!authorizes([policy(10).as_str()], WANTED));
    }

    #[test]
    fn a_policy_with_a_syntax_error_authorizes_nobody() {
        for (term, count) in [
            ("typo", 1),
            ("include", 1),
            ("include:", 1),
            ("exists", 1),
            ("ptr:", 1),
            ("a:", 1),
            ("a/33", 1),
            ("mx//129", 1),
            ("mx/", 1),
            ("a:%{l/}.example.net/33", 1),
            ("exists:%{z}.example.net", 1),
            ("x-note=%{z}", 1),
            ("include:example", 1),
            ("include:example..", 1),
            ("a:example.123", 1),
            ("mx:%{d}example", 1),
            ("ptr:example.net-", 1),
            ("a:example.net/24.", 1),
            ("redirect=example", 1),
            ("include:%{c}.example.net", 1),
            ("ptr:%{}.example.net", 1),
            ("a:%{d", 1),
            ("mx:%d.example.net", 1),
            ("a:%{d0}.example.net", 1),
            ("exists:%{ir2}.example.net", 1),
            ("redirect=%{z}.example.net", 1),
            ("ip4", 1),
            ("ip4:192.0.2.300", 1),
            ("ip4:192.0.2.0/33", 1),
            ("ip4:192.0.2.0/+8", 1),
            ("ip6:192.0.2.1", 1),
            ("all:example.net", 1),
            ("+", 1),
            ("+redirect=example.net", 1),
            ("redirect=", 1),
            ("exp=example.net", 2),
        ] {
            let terms = [term].repeat(count).join(" ");
            // Also after the `all`, where it would never be applied.
            for policy in [
                format!("v=spf1 {terms} include:mail.example.net ~all"),
                format!("v=spf1 include:mail.example.net ~all {terms}"),
            ] {
                assert_eq!(invalid_term(&policy), Some(term), "{policy}");
                assert!(!authorizes([policy.as_str()], WANTED), "{policy}");
            }
        }
    }

    #[test]
    fn every_kind_of_term_is_valid() {
        for policy in [
            "v=spf1",
            "V=SPF1  A  ?MX  -ALL",
            "v=spf1 a:example.net mx:example.net/24 a/24//64 mx//64 a:example.net//64 ~all",
            "v=spf1 a:%{l1r/}._spf.example.net mx:%{l/}.example.net/24//64 -all",
            "v=spf1 exists:%{I10R.-+,/_=}.a%%b%_c%-d.example.net redirect=%{d2}",
            "v=spf1 a:example.net/33%{d} -all",
            "v=spf1 a:one/two.example.net mx:one/two.example.net./24//64 a:%{d}/24 -all",
            "v=spf1 include:example.2fa a:example.1-2 exists:%{i}.}.example.net x-note=%{d}x ~all",
            "v=spf1 ptr ptr:example.net exists:%{i}._spf.example.net ~all",
            "v=spf1 ip4:192.0.2.1 ip4:192.0.2.0/24 ip6:2001:db8::/32 ip6:2001:db8::1 -all",
            "v=spf1 include:%{d}.example.net exp=why.example.net redirect=_spf.example.net",
            "v=spf1 x-note= other.tag=a:b/c -all",
        ] {
            assert_eq!(invalid_term(policy), None, "{policy}");
        }
    }

    #[test]
    fn a_name_with_two_policies_or_none_authorizes_nobody() {
        assert!(authorizes(["site-verification=abc123", WANTED], WANTED));
        assert!(!authorizes([WANTED, "v=spf1 mx -all"], WANTED));
        assert!(!authorizes(["site-verification=abc123"], WANTED));
        assert!(!authorizes([], WANTED));
    }
}
