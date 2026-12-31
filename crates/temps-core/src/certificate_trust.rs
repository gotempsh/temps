// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Certificates browsers stop accepting before they expire.
//!
//! On 15 March 2027 Chrome, Edge, Firefox and Apple's platforms stop
//! trusting every public certificate authority with an ECDSA P-256 key, root
//! or intermediate, whatever the dates of the certificates it signed:
//!
//! - Chrome: <https://groups.google.com/a/ccadb.org/g/public/c/E4M_IG6VT_o>
//! - Firefox: <https://groups.google.com/a/mozilla.org/g/dev-security-policy/c/Hz2eddjL68c>
//! - Apple: <https://github.com/apple/apple-root-program/blob/main/policy.md>, 1.7.1
//!
//! The key of the site's own certificate does not matter, and neither does a
//! private authority: the rule covers authorities the browsers ship.

use chrono::{DateTime, TimeDelta, Utc};
use x509_parser::prelude::{FromDer, X509Certificate};
use x509_parser::x509::SubjectPublicKeyInfo;

/// 2027-03-15T00:00:00Z, in seconds since the epoch.
const P256_AUTHORITIES_DISTRUSTED_AT: i64 = 1_805_068_800;

/// Why and when browsers stop accepting a certificate that has not expired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyDistrust {
    /// The authority above the certificate that loses its trust.
    pub authority: String,
    /// From when browsers refuse the certificate.
    pub at: DateTime<Utc>,
}

impl EarlyDistrust {
    /// Whether browsers refuse the certificate `now`, or only later.
    pub fn in_force(&self, now: DateTime<Utc>) -> bool {
        self.at <= now
    }
}

/// When browsers stop accepting the certificate `chain` (DER, leaf first, as
/// a server presents it) before it expires. `None` when they accept it until
/// then: no public P-256 authority is in the chain, or the certificate
/// expires first and its replacement comes from another authority.
pub fn early_distrust<C: AsRef<[u8]>>(chain: &[C]) -> Option<EarlyDistrust> {
    let (_, leaf) = X509Certificate::from_der(chain.first()?.as_ref()).ok()?;
    let at = DateTime::UNIX_EPOCH + TimeDelta::seconds(P256_AUTHORITIES_DISTRUSTED_AT);
    if leaf.validity().not_after.timestamp() <= at.timestamp() {
        return None;
    }
    let authority = public_p256_authority(chain)?;
    Some(EarlyDistrust { authority, at })
}

/// [`early_distrust`] of a PEM chain. `None` when `pem` holds no readable
/// certificate.
pub fn pem_early_distrust(pem: &str) -> Option<EarlyDistrust> {
    let chain: Vec<Vec<u8>> = x509_parser::pem::Pem::iter_from_buffer(pem.as_bytes())
        .filter_map(Result::ok)
        .filter(|block| block.label == "CERTIFICATE")
        .map(|block| block.contents)
        .collect();
    early_distrust(&chain)
}

/// Whether a root browsers ship signed `certificate`, and if so whether that
/// root's key is on P-256. The signature decides: a private authority can have
/// any name.
fn signed_by_public_root(certificate: &X509Certificate<'_>) -> Option<bool> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(root) = testing::trusted_root() {
        return key_that_signed(certificate, &root.subject, &root.key);
    }
    webpki_roots::TLS_SERVER_ROOTS
        .iter()
        .find_map(|root| key_that_signed(certificate, &root.subject, &root.subject_public_key_info))
}

/// Whether the key of a root is on P-256, when it is the one that signed
/// `certificate`. `subject` and `key` are the contents of the root's `Name`
/// and `SubjectPublicKeyInfo`, without their headers, as an anchor has them.
fn key_that_signed(certificate: &X509Certificate<'_>, subject: &[u8], key: &[u8]) -> Option<bool> {
    if certificate.issuer().as_raw() != der_sequence(subject) {
        return None;
    }
    let key = der_sequence(key);
    let (_, key) = SubjectPublicKeyInfo::from_der(&key).ok()?;
    certificate.verify_signature(Some(&key)).ok()?;
    Some(is_p256(&key))
}

/// `contents` as a DER `SEQUENCE`.
fn der_sequence(contents: &[u8]) -> Vec<u8> {
    let length = contents.len().to_be_bytes();
    let length = &length[length.iter().take_while(|byte| **byte == 0).count()..];
    let mut der = vec![0x30];
    match length {
        [] => der.push(0),
        [short @ ..=0x7f] => der.push(*short),
        // At most eight bytes, the size of a `usize`.
        long => {
            der.push(0x80 | long.len() as u8);
            der.extend_from_slice(long);
        }
    }
    der.extend_from_slice(contents);
    der
}

/// The name of an authority with a P-256 key on the way from the leaf of
/// `chain` to a public root. Certificates of `chain` that are not on that way
/// do not count.
fn public_p256_authority<C: AsRef<[u8]>>(chain: &[C]) -> Option<String> {
    let certificates: Vec<X509Certificate<'_>> = chain
        .iter()
        .filter_map(|der| X509Certificate::from_der(der.as_ref()).ok())
        .map(|(_, certificate)| certificate)
        .collect();
    let mut current = certificates.first()?;
    let mut found = None;
    // Bounded, because certificates can name each other as issuer.
    for _ in 0..certificates.len() {
        if let Some(root_is_p256) = signed_by_public_root(current) {
            return found.or_else(|| root_is_p256.then(|| display_name(current.issuer())));
        }
        current = certificates.iter().find(|authority| {
            authority.subject().as_raw() == current.issuer().as_raw()
                && current
                    .verify_signature(Some(authority.public_key()))
                    .is_ok()
        })?;
        if found.is_none() && is_p256(current.public_key()) {
            found = Some(display_name(current.subject()));
        }
    }
    None
}

fn is_p256(key: &SubjectPublicKeyInfo<'_>) -> bool {
    key.algorithm
        .parameters
        .as_ref()
        .and_then(|curve| curve.as_oid().ok())
        .is_some_and(|curve| curve == x509_parser::oid_registry::OID_EC_P256)
}

/// "WE1 (Google Trust Services)": the common name and who operates it.
fn display_name(name: &x509_parser::x509::X509Name<'_>) -> String {
    let common_name = name
        .iter_common_name()
        .next()
        .and_then(|value| value.as_str().ok());
    let organization = name
        .iter_organization()
        .next()
        .and_then(|value| value.as_str().ok());
    match (common_name, organization) {
        (Some(common_name), Some(organization)) => format!("{common_name} ({organization})"),
        (Some(one), None) | (None, Some(one)) => one.to_string(),
        (None, None) => name.to_string(),
    }
}

/// Lets a test use a root of its own as the one browsers ship. No test can
/// sign with the key of a real one.
#[cfg(any(test, feature = "test-support"))]
#[allow(clippy::expect_used, reason = "test support, never in a release")]
pub mod testing {
    use super::{FromDer, X509Certificate};
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Valid from 2020 until 2028, for `shop.example.com`, under a P-256
    /// authority of [`EXAMPLE_ROOT`].
    pub const P256_AUTHORITY_CERTIFICATE: &str =
        include_str!("../testdata/certificate-under-a-p256-authority.pem");

    const EXAMPLE_ROOT: &str = include_str!("../testdata/example-public-root.pem");

    pub(super) struct Root {
        pub(super) subject: Vec<u8>,
        pub(super) key: Vec<u8>,
    }

    thread_local! {
        static ROOT: RefCell<Option<Rc<Root>>> = const { RefCell::new(None) };
    }

    pub(super) fn trusted_root() -> Option<Rc<Root>> {
        ROOT.with_borrow(Clone::clone)
    }

    /// Restores the previous root when dropped.
    #[must_use]
    pub struct PublicRootForTest(Option<Rc<Root>>);

    impl Drop for PublicRootForTest {
        fn drop(&mut self) {
            ROOT.set(self.0.take());
        }
    }

    /// The root of [`P256_AUTHORITY_CERTIFICATE`] is the public one, for this
    /// thread.
    pub fn trust_the_example_root() -> PublicRootForTest {
        let (_, pem) = x509_parser::pem::parse_x509_pem(EXAMPLE_ROOT.as_bytes())
            .expect("the example root is PEM");
        trust(&pem.contents)
    }

    /// The root `der` is the public one, for this thread.
    pub(super) fn trust(der: &[u8]) -> PublicRootForTest {
        let (_, root) = X509Certificate::from_der(der).expect("the root is a certificate");
        let contents = |der: &[u8]| {
            x509_parser::asn1_rs::Any::from_der(der)
                .expect("DER")
                .1
                .data
                .to_vec()
        };
        PublicRootForTest(ROOT.replace(Some(Rc::new(Root {
            subject: contents(root.subject().as_raw()),
            key: contents(root.public_key().raw),
        }))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
        SignatureAlgorithm, PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384,
    };

    fn root_name() -> DistinguishedName {
        let mut name = DistinguishedName::new();
        name.push(DnType::OrganizationName, "Example Trust");
        name.push(DnType::CommonName, "Example Root");
        name
    }

    fn authority(name: DistinguishedName) -> CertificateParams {
        let mut params = CertificateParams::default();
        params.distinguished_name = name;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
    }

    fn after_the_date(days: i64) -> time::OffsetDateTime {
        time::OffsetDateTime::from_unix_timestamp(P256_AUTHORITIES_DISTRUSTED_AT).unwrap()
            + time::Duration::days(days)
    }

    struct Keys {
        root: &'static SignatureAlgorithm,
        intermediate: &'static SignatureAlgorithm,
        leaf: &'static SignatureAlgorithm,
    }

    /// The root, and the leaf and intermediate as a server presents them.
    fn chain(keys: &Keys, leaf_expires: time::OffsetDateTime) -> (Vec<u8>, Vec<Vec<u8>>) {
        let root_key = KeyPair::generate_for(keys.root).unwrap();
        let root = authority(root_name()).self_signed(&root_key).unwrap();
        let mut name = DistinguishedName::new();
        name.push(DnType::OrganizationName, "Example Trust");
        name.push(DnType::CommonName, "EX1");
        let intermediate_key = KeyPair::generate_for(keys.intermediate).unwrap();
        let intermediate = authority(name.clone())
            .signed_by(
                &intermediate_key,
                &Issuer::new(authority(root_name()), root_key),
            )
            .unwrap();
        let mut leaf = CertificateParams::new(vec!["app.example.com".to_string()]).unwrap();
        leaf.not_after = leaf_expires;
        let leaf = leaf
            .signed_by(
                &KeyPair::generate_for(keys.leaf).unwrap(),
                &Issuer::new(authority(name), intermediate_key),
            )
            .unwrap();
        (
            root.der().to_vec(),
            vec![leaf.der().to_vec(), intermediate.der().to_vec()],
        )
    }

    const P256: &SignatureAlgorithm = &PKCS_ECDSA_P256_SHA256;
    const P384: &SignatureAlgorithm = &PKCS_ECDSA_P384_SHA384;

    #[test]
    fn a_public_p256_authority_ends_the_trust_on_15_march_2027() {
        let keys = Keys {
            root: P384,
            intermediate: P256,
            leaf: P384,
        };
        let (root, chain) = chain(&keys, after_the_date(1));
        let _root = testing::trust(&root);
        let distrust = early_distrust(&chain).expect("refused before it expires");
        assert_eq!(distrust.authority, "EX1 (Example Trust)");
        assert_eq!(distrust.at.to_rfc3339(), "2027-03-15T00:00:00+00:00");
        assert!(!distrust.in_force(distrust.at - TimeDelta::seconds(1)));
        assert!(distrust.in_force(distrust.at));
    }

    #[test]
    fn a_pem_file_is_read_like_a_presented_chain() {
        let _root = testing::trust_the_example_root();
        let distrust = pem_early_distrust(testing::P256_AUTHORITY_CERTIFICATE).unwrap();
        assert_eq!(distrust.authority, "EX1 (Example Trust)");
    }

    /// The site's own key is not what browsers refuse.
    #[test]
    fn a_p256_key_of_the_site_itself_is_accepted() {
        let keys = Keys {
            root: P384,
            intermediate: P384,
            leaf: P256,
        };
        let (root, chain) = chain(&keys, after_the_date(1));
        let _root = testing::trust(&root);
        assert_eq!(early_distrust(&chain), None);
    }

    /// It is replaced before the date, by an authority that is accepted.
    #[test]
    fn a_certificate_that_expires_first_is_left_alone() {
        let keys = Keys {
            root: P256,
            intermediate: P256,
            leaf: P256,
        };
        let (root, chain) = chain(&keys, after_the_date(0));
        let _root = testing::trust(&root);
        assert_eq!(early_distrust(&chain), None);
    }

    /// Whatever it is called: here it has the name of the public one.
    #[test]
    fn a_private_authority_is_not_the_browsers_to_distrust() {
        let keys = Keys {
            root: P256,
            intermediate: P256,
            leaf: P256,
        };
        let (private_root, mut chain) = chain(&keys, after_the_date(1));
        let _root = testing::trust_the_example_root();
        assert_eq!(early_distrust(&chain), None);
        chain.push(private_root);
        assert_eq!(early_distrust(&chain), None);
    }

    /// A server does not have to present the root.
    #[test]
    fn a_p256_root_counts_presented_or_not() {
        let keys = Keys {
            root: P256,
            intermediate: P384,
            leaf: P384,
        };
        let (root, mut chain) = chain(&keys, after_the_date(1));
        let _root = testing::trust(&root);
        for _ in 0..2 {
            let distrust = early_distrust(&chain).expect("refused before it expires");
            assert_eq!(distrust.authority, "Example Root (Example Trust)");
            chain.push(root.clone());
        }
    }

    /// Bundles carry certificates the leaf does not need.
    #[test]
    fn an_authority_that_did_not_sign_the_leaf_does_not_count() {
        let keys = |intermediate| Keys {
            root: P384,
            intermediate,
            leaf: P384,
        };
        let (root, mut chain_of_site) = chain(&keys(P384), after_the_date(1));
        let (_, unrelated) = chain(&keys(P256), after_the_date(1));
        chain_of_site.insert(1, unrelated[1].clone());
        let _root = testing::trust(&root);
        assert_eq!(early_distrust(&chain_of_site), None);
    }

    /// Every root browsers ship can be compared with, by name and key.
    #[test]
    fn the_shipped_roots_are_readable() {
        let mut p256 = Vec::new();
        for root in webpki_roots::TLS_SERVER_ROOTS {
            let subject = der_sequence(&root.subject);
            let (rest, name) = x509_parser::x509::X509Name::from_der(&subject).unwrap();
            assert!(rest.is_empty());
            let key = der_sequence(&root.subject_public_key_info);
            let (rest, key) = SubjectPublicKeyInfo::from_der(&key).unwrap();
            assert!(rest.is_empty());
            if is_p256(&key) {
                p256.push(display_name(&name));
            }
        }
        assert!(p256.contains(&"Amazon Root CA 3 (Amazon)".to_string()));
        assert!(!p256.iter().any(|name| name.starts_with("ISRG")));
    }

    #[test]
    fn what_cannot_be_read_is_not_reported() {
        assert_eq!(pem_early_distrust(""), None);
        assert_eq!(pem_early_distrust("certificate"), None);
        assert_eq!(early_distrust::<Vec<u8>>(&[]), None);
        assert_eq!(early_distrust(&[b"not a certificate"]), None);
    }
}
