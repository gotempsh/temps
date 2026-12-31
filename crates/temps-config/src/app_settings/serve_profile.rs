// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the recorded serve profile (`AppSettings::serve_profile`) reads as.

/// The profile in a settings document that does not parse as a whole.
///
/// A standalone proxy starts local containers unless this says
/// `control-plane`, so an unrelated bad section must not read as "never
/// recorded". Something that is not a name is kept as written: the proxy knows
/// no such profile and refuses.
pub(super) fn recorded(document: &serde_json::Value) -> Option<String> {
    match document.get("serve_profile") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(profile)) => Some(profile.clone()),
        Some(other) => Some(other.to_string()),
    }
}
