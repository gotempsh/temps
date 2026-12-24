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
/// one, then the others in a fixed order. `None` when it is not a tag list,
/// which one with an empty tag before the final `;` is not. A repeated tag is
/// kept, so an invalid list never equals a valid one.
fn parse(text: &str) -> Option<Vec<(&str, String)>> {
    let text = text.trim();
    let mut tags = text
        .strip_suffix(';')
        .unwrap_or(text)
        .split(';')
        .map(|tag| {
            let (name, value) = tag.split_once('=')?;
            Some((name.trim(), value.trim().to_string()))
        })
        .collect::<Option<Vec<_>>>()?;
    let dmarc = tags
        .first()
        .is_some_and(|(name, value)| *name == "v" && value.eq_ignore_ascii_case("DMARC1"));
    if !dmarc {
        // A public key may be folded anywhere (RFC 6376 §3.6.1); a space
        // inside any other value changes it.
        for (_, key) in tags.iter_mut().filter(|(name, _)| *name == "p") {
            key.retain(|c| !c.is_ascii_whitespace());
        }
    }
    let version_first = tags.first().is_some_and(|(name, _)| *name == "v");
    tags.get_mut(usize::from(version_first)..)?.sort();
    Some(tags)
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
            // Invalid: an empty tag, or a space inside a value.
            "v=DKIM1;; k=rsa; p=AbC123+/xyz==",
            "v=DKIM1; k=rsa; p=AbC123+/xyz==;;",
            "v=DK IM1; k=rsa; p=AbC123+/xyz==",
            "v=DKIM1; k=r sa; p=AbC123+/xyz==",
        ] {
            assert!(!same(KEY, other), "{other}");
        }
        assert!(!same("", ""));
        // `p` is a policy in DMARC, not a key that may be folded.
        assert!(same("v=DMARC1;p=reject;", "v=DMARC1; p=reject"));
        assert!(!same("v=DMARC1; p=re ject", "v=DMARC1; p=reject"));
    }
}
