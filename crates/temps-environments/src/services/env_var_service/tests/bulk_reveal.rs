// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The bulk reveal's split of a listing into the regular variables, returned
//! with their plaintext, and the secrets, named by key only.

use super::*;

fn listed(id: i32, key: &str, is_secret: bool) -> EnvVarWithEnvironments {
    EnvVarWithEnvironments {
        id,
        project_id: 7,
        key: key.to_string(),
        value: (!is_secret).then(|| format!("value-of-{key}")),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        environments: Vec::new(),
        include_in_preview: false,
        is_secret,
        secret_suggestion: None,
    }
}

/// A bulk reveal returns the regular values in the list's order and
/// names the secrets by key only.
#[test]
fn a_bulk_reveal_keeps_regular_values_and_names_only_the_secrets() {
    let values = split_revealable(vec![
        listed(1, "API_URL", false),
        listed(2, "STRIPE_KEY", true),
        listed(3, "DATABASE_URL", false),
    ]);
    let revealed: Vec<(i32, &str, &str)> = values
        .variables
        .iter()
        .map(|v| (v.id, v.key.as_str(), v.value.as_str()))
        .collect();
    assert_eq!(
        revealed,
        [
            (1, "API_URL", "value-of-API_URL"),
            (3, "DATABASE_URL", "value-of-DATABASE_URL"),
        ]
    );
    assert_eq!(values.omitted_secret_keys, ["STRIPE_KEY"]);

    let empty = split_revealable(Vec::new());
    assert!(empty.variables.is_empty() && empty.omitted_secret_keys.is_empty());
}
