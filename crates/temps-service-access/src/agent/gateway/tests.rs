// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

#[test]
fn session_tokens_are_looked_up_by_their_sha256() {
    // The SHA-256 test vector of "abc".
    assert_eq!(
        token_hash("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn certificates_are_wrapped_as_pem_in_64_column_lines() {
    let pem = der_to_pem(&[0u8; 100]);
    let lines: Vec<_> = pem.lines().collect();
    assert_eq!(lines.first(), Some(&"-----BEGIN CERTIFICATE-----"));
    assert_eq!(lines.last(), Some(&"-----END CERTIFICATE-----"));
    assert!(lines[1..lines.len() - 1]
        .iter()
        .all(|line| line.len() <= 64));
    let body: String = lines[1..lines.len() - 1].concat();
    assert_eq!(STANDARD.decode(body).unwrap(), vec![0u8; 100]);
}
