// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Only rendered by the preset tests, never built: the dependency on
//! `reqwest` (default features, so `native-tls` and `openssl-sys`) is what
//! the Rust preset reacts to.

fn main() {
    let _client = reqwest::Client::new();
    println!("sample-rust-openssl-ok");
}
