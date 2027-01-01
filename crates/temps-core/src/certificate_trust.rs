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

/// How many signatures one chain may cost. A real one needs a handful, but a
/// server can present many copies of an authority that all name each other.
const SIGNATURE_CHECKS: usize = 50;

/// Checks signatures until [`SIGNATURE_CHECKS`] are spent.
struct SignatureChecks {
    left: usize,
}

impl SignatureChecks {
    /// Whether `key` signed `certificate`. No once the checks are spent.
    fn signed(&mut self, certificate: &X509Certificate<'_>, key: &SubjectPublicKeyInfo) -> bool {
        let Some(left) = self.left.checked_sub(1) else {
            return false;
        };
        self.left = left;
        certificate.verify_signature(Some(key)).is_ok()
    }
}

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
/// expires first and its replacement comes from another authority. Also `None`
/// for a chain that takes more than [`SIGNATURE_CHECKS`] to follow.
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
fn signed_by_public_root(
    certificate: &X509Certificate<'_>,
    checks: &mut SignatureChecks,
) -> Option<bool> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(root) = testing::trusted_root() {
        return key_that_signed(certificate, &root.subject, &root.key, checks);
    }
    webpki_roots::TLS_SERVER_ROOTS.iter().find_map(|root| {
        key_that_signed(
            certificate,
            &root.subject,
            &root.subject_public_key_info,
            checks,
        )
    })
}

/// Whether the key of a root is on P-256, when it is the one that signed
/// `certificate`. `subject` and `key` are the contents of the root's `Name`
/// and `SubjectPublicKeyInfo`, without their headers, as an anchor has them.
fn key_that_signed(
    certificate: &X509Certificate<'_>,
    subject: &[u8],
    key: &[u8],
    checks: &mut SignatureChecks,
) -> Option<bool> {
    if certificate.issuer().as_raw() != der_sequence(subject) {
        return None;
    }
    let key = der_sequence(key);
    let (_, key) = SubjectPublicKeyInfo::from_der(&key).ok()?;
    checks.signed(certificate, &key).then(|| is_p256(&key))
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

/// The name of an authority with a P-256 key that every lasting way from the
/// leaf of `chain` to a public root goes through. A bundle can offer several
/// ways, with authorities signed by more than one root, and browsers take any
/// they accept. Certificates of `chain` that are on no way do not count.
fn public_p256_authority<C: AsRef<[u8]>>(chain: &[C]) -> Option<String> {
    let certificates: Vec<X509Certificate<'_>> = chain
        .iter()
        .filter_map(|der| X509Certificate::from_der(der.as_ref()).ok())
        .map(|(_, certificate)| certificate)
        .collect();
    // Whoever presents the chain decides what is in it, and signatures are slow
    // to check: only those of certificates above the leaf are.
    let mut checks = SignatureChecks {
        left: SIGNATURE_CHECKS,
    };
    let mut issuers = vec![Vec::new(); certificates.len()];
    let mut root_is_p256 = vec![None; certificates.len()];
    let mut above_leaf = vec![0];
    let mut next = 0;
    while let Some(&index) = above_leaf.get(next) {
        let certificate = certificates.get(index)?;
        root_is_p256[index] = signed_by_public_root(certificate, &mut checks);
        issuers[index] = issuers_of(certificate, &certificates, &mut checks);
        for issuer in &issuers[index] {
            if !above_leaf.contains(issuer) {
                above_leaf.push(*issuer);
            }
        }
        if checks.left == 0 {
            // What was not followed could be another way to a public root.
            return None;
        }
        next += 1;
    }

    // An authority that expires by then keeps nothing trusted.
    let lasts = |index: usize| {
        let authority = &certificates[index];
        !is_p256(authority.public_key())
            && authority.validity().not_after.timestamp() > P256_AUTHORITIES_DISTRUSTED_AT
    };
    if ways_up(&issuers, 0, lasts)
        .iter()
        .any(|index| root_is_p256[*index] == Some(false))
    {
        return None;
    }
    above_leaf.into_iter().find_map(|index| {
        let certificate = &certificates[index];
        let leads_to_a_root = || {
            ways_up(&issuers, index, |_| true)
                .iter()
                .any(|above| root_is_p256[*above].is_some())
        };
        if index != 0 && is_p256(certificate.public_key()) && leads_to_a_root() {
            return Some(display_name(certificate.subject()));
        }
        (root_is_p256[index] == Some(true)).then(|| display_name(certificate.issuer()))
    })
}

/// Where the authorities that signed `certificate` are in `certificates`,
/// whose first is the site's own and signs nothing.
fn issuers_of(
    certificate: &X509Certificate<'_>,
    certificates: &[X509Certificate<'_>],
    checks: &mut SignatureChecks,
) -> Vec<usize> {
    (1..certificates.len())
        .filter(|index| {
            let authority = &certificates[*index];
            authority.subject().as_raw() == certificate.issuer().as_raw()
                && checks.signed(certificate, authority.public_key())
        })
        .collect()
}

/// `from` and every `allowed` authority above it, nearest first. Each is there
/// once, because certificates can name each other as issuer.
fn ways_up(issuers: &[Vec<usize>], from: usize, allowed: impl Fn(usize) -> bool) -> Vec<usize> {
    let mut found = vec![from];
    let mut next = 0;
    while next < found.len() {
        for issuer in issuers.get(found[next]).into_iter().flatten() {
            if !found.contains(issuer) && allowed(*issuer) {
                found.push(*issuer);
            }
        }
        next += 1;
    }
    found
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

    fn named(common_name: &str) -> DistinguishedName {
        let mut name = DistinguishedName::new();
        name.push(DnType::CommonName, common_name);
        name
    }

    /// An authority's certificate, and the authority to sign with.
    fn issued(
        name: &str,
        key: &KeyPair,
        issuer: &Issuer<'_, KeyPair>,
    ) -> (Vec<u8>, Issuer<'static, KeyPair>) {
        issued_until(after_the_date(365), name, key, issuer)
    }

    fn issued_until(
        expires: time::OffsetDateTime,
        name: &str,
        key: &KeyPair,
        issuer: &Issuer<'_, KeyPair>,
    ) -> (Vec<u8>, Issuer<'static, KeyPair>) {
        let mut params = authority(named(name));
        params.not_after = expires;
        let certificate = params.signed_by(key, issuer).unwrap();
        let key = KeyPair::try_from(key.serialize_der()).unwrap();
        (
            certificate.der().to_vec(),
            Issuer::new(authority(named(name)), key),
        )
    }

    fn site(issuer: &Issuer<'_, KeyPair>) -> Vec<u8> {
        let mut leaf = CertificateParams::new(vec!["app.example.com".to_string()]).unwrap();
        leaf.not_after = after_the_date(1);
        let key = KeyPair::generate_for(P384).unwrap();
        leaf.signed_by(&key, issuer).unwrap().der().to_vec()
    }

    fn root(name: &str) -> (Vec<u8>, Issuer<'static, KeyPair>) {
        let key = KeyPair::generate_for(P384).unwrap();
        let certificate = authority(named(name)).self_signed(&key).unwrap();
        (
            certificate.der().to_vec(),
            Issuer::new(authority(named(name)), key),
        )
    }

    /// One authority, signed by a root that is gone and by a shipped one.
    #[test]
    fn a_cross_signed_authority_counts_whichever_comes_first() {
        let (public, public_root) = root("Public Root");
        let (_, retired_root) = root("Retired Root");
        let key = KeyPair::generate_for(P256).unwrap();
        let (by_retired, _) = issued("EX1", &key, &retired_root);
        let (by_public, ex1) = issued("EX1", &key, &public_root);
        let leaf = site(&ex1);
        let _root = testing::trust(&public);
        for bundle in [
            [leaf.clone(), by_retired.clone(), by_public.clone()],
            [leaf.clone(), by_public.clone(), by_retired.clone()],
        ] {
            let distrust = early_distrust(&bundle).expect("refused before it expires");
            assert_eq!(distrust.authority, "EX1");
        }
        assert_eq!(early_distrust(&[leaf, by_retired]), None);
    }

    /// Browsers take the way without a P-256 authority when there is one.
    #[test]
    fn a_second_way_without_a_p256_authority_keeps_the_trust() {
        let (public, public_root) = root("Public Root");
        let old_key = KeyPair::generate_for(P256).unwrap();
        let (old, old_authority) = issued("Old Authority", &old_key, &public_root);
        let key = KeyPair::generate_for(P384).unwrap();
        let (through_old, _) = issued("EX1", &key, &old_authority);
        let (direct, ex1) = issued("EX1", &key, &public_root);
        let leaf = site(&ex1);
        let _root = testing::trust(&public);

        let only_way = [leaf.clone(), through_old.clone(), old.clone()];
        let distrust = early_distrust(&only_way).expect("refused before it expires");
        assert_eq!(distrust.authority, "Old Authority");
        assert_eq!(early_distrust(&[leaf, through_old, old, direct]), None);
    }

    /// A way that has expired by the date does not keep the certificate
    /// accepted, wherever it is in the bundle.
    #[test]
    fn a_second_way_that_expires_first_does_not_keep_the_trust() {
        let (public, public_root) = root("Public Root");
        let shared_key = KeyPair::generate_for(P384).unwrap();
        let (shared, shared_authority) = issued("Shared", &shared_key, &public_root);
        let old_key = KeyPair::generate_for(P256).unwrap();
        let (old, old_authority) = issued("Old Authority", &old_key, &shared_authority);
        let key = KeyPair::generate_for(P384).unwrap();
        let (through_old, _) = issued("EX1", &key, &old_authority);
        let (direct, ex1) = issued_until(after_the_date(-1), "EX1", &key, &shared_authority);
        let leaf = site(&ex1);
        let _root = testing::trust(&public);

        let orders = [
            [&leaf, &direct, &through_old, &old, &shared],
            [&leaf, &through_old, &old, &shared, &direct],
        ];
        for bundle in orders {
            let distrust = early_distrust(&bundle).expect("refused before it expires");
            assert_eq!(distrust.authority, "Old Authority");
        }
        // Without the other way it expires, but no P-256 authority is to blame.
        assert_eq!(early_distrust(&[&leaf, &direct, &shared]), None);
    }

    /// Copies of an authority all sign each other. A few are followed; a chain
    /// made of many is given up on instead of checking each against every other.
    #[test]
    fn many_copies_of_an_authority_do_not_cost_a_check_for_each_pair() {
        let key = KeyPair::generate_for(P256).unwrap();
        let copies = |count: usize| -> Vec<Vec<u8>> {
            (0..count)
                .map(|_| authority(named("EX1")).self_signed(&key).unwrap())
                .map(|copy| copy.der().to_vec())
                .collect()
        };
        let public = copies(1).remove(0);
        let own_key = KeyPair::try_from(key.serialize_der()).unwrap();
        let leaf = site(&Issuer::new(authority(named("EX1")), own_key));
        let _root = testing::trust(&public);

        let chain = |count| [vec![leaf.clone()], copies(count)].concat();
        let distrust = early_distrust(&chain(3)).expect("refused before it expires");
        assert_eq!(distrust.authority, "EX1");
        assert_eq!(early_distrust(&chain(100)), None);
    }

    /// Certificates that signed each other lead nowhere, and end the search.
    #[test]
    fn authorities_that_signed_each_other_are_not_followed_forever() {
        let (_, start) = root("Start");
        let first = KeyPair::generate_for(P256).unwrap();
        let second = KeyPair::generate_for(P256).unwrap();
        let (_, as_first) = issued("First", &first, &start);
        let (_, as_second) = issued("Second", &second, &start);
        let (first_by_second, _) = issued("First", &first, &as_second);
        let (second_by_first, _) = issued("Second", &second, &as_first);
        let _root = testing::trust_the_example_root();
        assert_eq!(
            early_distrust(&[site(&as_first), first_by_second, second_by_first]),
            None
        );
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
