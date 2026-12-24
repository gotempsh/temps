// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! DKIM keys and DMARC policies compared the way a receiver reads them: as
//! `tag=value` lists (RFC 6376 §3.2, RFC 7489 §6.4), not as text.
//!
//! Adding a record and checking the live one share these rules, so setup
//! never calls a key "in place" that verification would not accept.

/// Whether two tag lists say the same. Spaces around tags, a final `;` and
/// the order of the tags after the first carry no meaning. Letter case does:
/// the key in `p` depends on it.
pub fn same(left: &str, right: &str) -> bool {
    match (parse(left), parse(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// The tags of `text`: the first one, which must be the version where there is
/// one, then the others in a fixed order. `None` when it is not a tag list. A
/// repeated tag is kept, so an invalid list never equals a valid one.
fn parse(text: &str) -> Option<Vec<(&str, String)>> {
    let mut tags = text
        .split(';')
        .filter(|tag| !tag.trim().is_empty())
        .map(|tag| {
            let (name, value) = tag.split_once('=')?;
            // Values may be folded, which a long key often is.
            let value = value.split_whitespace().collect();
            Some((name.trim(), value))
        })
        .collect::<Option<Vec<_>>>()?;
    let version_first = tags.first().is_some_and(|(name, _)| *name == "v");
    tags.get_mut(usize::from(version_first)..)?.sort();
    (!tags.is_empty()).then_some(tags)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "v=DKIM1; k=rsa; p=AbC123+/xyz==";

    #[test]
    fn spacing_and_order_carry_no_meaning() {
        for other in [
            KEY,
            "v=DKIM1;k=rsa;p=AbC123+/xyz==",
            " v = DKIM1 ;  k = rsa ; p = AbC123+/xyz== ; ",
            "v=DKIM1; p=AbC123+/xyz==; k=rsa",
            "v=DKIM1; k=rsa; p=AbC123 +/xyz==",
        ] {
            assert!(same(KEY, other), "{other}");
            assert!(same(other, KEY), "{other}");
        }
    }

    #[test]
    fn a_list_that_says_something_else_differs() {
        for other in [
            "",
            ";",
            "site-verification",
            "v=DKIM1; k=rsa; p=abc123+/xyz==",
            "v=DKIM1; k=rsa; p=",
            "v=DKIM1; k=rsa; t=y; p=AbC123+/xyz==",
            "v=DKIM1; k=ed25519; p=AbC123+/xyz==",
            // Invalid: the version is not first, or a tag is repeated.
            "k=rsa; v=DKIM1; p=AbC123+/xyz==",
            "v=DKIM1; k=rsa; p=AbC123+/xyz==; p=AbC123+/xyz==",
            "v=DKIM1; k=rsa; p=AbC123+/xyz==; stray",
        ] {
            assert!(!same(KEY, other), "{other}");
        }
        assert!(!same("", ""));
    }
}
