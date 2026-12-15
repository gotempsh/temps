// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which names a stored certificate lists.
//!
//! Temps orders a wildcard certificate for `*.example.com` with
//! `example.com` as a second name, so a handshake for `example.com` can be
//! answered with it. A wildcard certificate imported from elsewhere may not
//! list the base name, so a listener serves a wildcard row for its base name
//! only after reading that name from the certificate itself.

use x509_parser::extensions::GeneralName;
use x509_parser::prelude::{FromDer, X509Certificate};

/// Whether the DER-encoded certificate lists `name` as a DNS Subject
/// Alternative Name, compared case-insensitively and ignoring a trailing dot
/// on either side. A wildcard entry (`*.example.com`) matches only the same
/// wildcard text, never a name it would cover. `false` when the certificate
/// cannot be parsed or has no Subject Alternative Name extension.
pub fn der_lists_dns_name(der: &[u8], name: &str) -> bool {
    let wanted = name.trim_end_matches('.');
    if wanted.is_empty() {
        return false;
    }
    let Ok((_, certificate)) = X509Certificate::from_der(der) else {
        return false;
    };
    let Ok(Some(san)) = certificate.subject_alternative_name() else {
        return false;
    };
    san.value.general_names.iter().any(|general| match general {
        GeneralName::DNSName(listed) => listed.trim_end_matches('.').eq_ignore_ascii_case(wanted),
        _ => false,
    })
}

/// Whether the first (leaf) certificate of the PEM chain `pem` lists `name`
/// as a DNS Subject Alternative Name ([`der_lists_dns_name`]). `false` when
/// `pem` holds no readable certificate.
pub fn pem_leaf_lists_dns_name(pem: &str, name: &str) -> bool {
    let Some(leaf) = x509_parser::pem::Pem::iter_from_buffer(pem.as_bytes())
        .filter_map(Result::ok)
        .find(|block| block.label == "CERTIFICATE")
    else {
        return false;
    };
    der_lists_dns_name(&leaf.contents, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn certificate(names: &[&str]) -> rcgen::CertifiedKey<rcgen::KeyPair> {
        rcgen::generate_simple_self_signed(
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
        )
        .expect("generate a test certificate")
    }

    #[test]
    fn a_wildcard_ordered_with_its_base_name_lists_it() {
        let issued = certificate(&["*.example.com", "example.com"]);
        let pem = issued.cert.pem();
        assert!(pem_leaf_lists_dns_name(&pem, "example.com"));
        assert!(pem_leaf_lists_dns_name(&pem, "*.example.com"));
        assert!(der_lists_dns_name(issued.cert.der(), "example.com"));
    }

    #[test]
    fn a_wildcard_without_its_base_name_does_not_list_it() {
        let pem = certificate(&["*.example.com"]).cert.pem();
        assert!(!pem_leaf_lists_dns_name(&pem, "example.com"));
        // A wildcard entry is not read as covering the names under it.
        assert!(!pem_leaf_lists_dns_name(&pem, "app.example.com"));
    }

    #[test]
    fn names_compare_without_case_or_trailing_dot() {
        let pem = certificate(&["*.example.com", "example.com"]).cert.pem();
        assert!(pem_leaf_lists_dns_name(&pem, "EXAMPLE.com"));
        assert!(pem_leaf_lists_dns_name(&pem, "example.com."));
        assert!(!pem_leaf_lists_dns_name(&pem, ""));
        assert!(!pem_leaf_lists_dns_name(&pem, "example.org"));
    }

    #[test]
    fn only_the_leaf_of_a_chain_counts() {
        let leaf = certificate(&["*.example.com"]).cert.pem();
        let intermediate = certificate(&["example.com"]).cert.pem();
        assert!(!pem_leaf_lists_dns_name(
            &format!("{leaf}{intermediate}"),
            "example.com"
        ));
    }

    #[test]
    fn unreadable_input_lists_nothing() {
        assert!(!pem_leaf_lists_dns_name("CERT_PEM", "example.com"));
        assert!(!pem_leaf_lists_dns_name("", "example.com"));
        assert!(!der_lists_dns_name(&[1, 2, 3], "example.com"));
    }
}
