// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeSet;

use serde_json::json;
use temps_core::stored_encryption::{Form, Placement, ANY_KEY, ENCRYPTED_COLUMNS};

use super::*;
use crate::services::git_provider::AuthMethod;

fn encryption(key: char) -> EncryptionService {
    EncryptionService::new(&key.to_string().repeat(64)).unwrap()
}

/// Every auth method, with `SECRET` in each value that is one. A new variant
/// does not compile until it is added here.
fn every_method() -> Vec<AuthMethod> {
    let secret = |name: &str| format!("SECRET-{name}");
    let methods = vec![
        AuthMethod::GitHubApp {
            app_id: 42,
            client_id: "client".into(),
            client_secret: secret("client"),
            private_key: secret("key"),
            webhook_secret: secret("webhook"),
        },
        AuthMethod::GitLabApp {
            app_id: "app".into(),
            app_secret: secret("app"),
            redirect_uri: "https://example.com/callback".into(),
        },
        AuthMethod::OAuth {
            client_id: "client".into(),
            client_secret: secret("client"),
            redirect_uri: "https://example.com/callback".into(),
        },
        AuthMethod::PersonalAccessToken {
            token: secret("token"),
        },
        AuthMethod::BasicAuth {
            username: "deploy".into(),
            password: secret("password"),
        },
        AuthMethod::SSHKey {
            private_key: secret("key"),
            public_key: "ssh-ed25519 AAAA".into(),
        },
    ];
    for method in &methods {
        match method {
            AuthMethod::GitHubApp { .. }
            | AuthMethod::GitLabApp { .. }
            | AuthMethod::OAuth { .. }
            | AuthMethod::PersonalAccessToken { .. }
            | AuthMethod::BasicAuth { .. }
            | AuthMethod::SSHKey { .. } => {}
        }
    }
    methods
}

#[test]
fn no_auth_method_is_stored_with_a_readable_secret() {
    let service = encryption('a');
    for method in every_method() {
        let entered = serde_json::to_value(&method).unwrap();
        assert!(entered.to_string().contains("SECRET"));
        let stored = seal(&service, &entered).unwrap();
        assert!(!stored.to_string().contains("SECRET"), "{stored}");
        assert_eq!(open(&service, &stored).unwrap(), entered);
        // The stored document is still one of the same method.
        let parsed: AuthMethod = serde_json::from_value(stored).unwrap();
        assert_eq!(
            std::mem::discriminant(&parsed),
            std::mem::discriminant(&method)
        );
    }
}

#[test]
fn what_is_no_secret_stays_readable() {
    let config = json!({
        "app_id": 42, "client_id": "client", "slug": "shop", "username": "deploy",
        "public_key": "ssh-ed25519 AAAA", "redirect_uri": "https://example.com",
        "ping_received_at": "2026-12-01T00:00:00Z", "token": "", "password": null,
    });
    assert_eq!(seal(&encryption('a'), &config).unwrap(), config);
}

#[test]
fn older_forms_are_read() {
    let service = encryption('a');
    let plain = json!({"token": "plain-token"});
    assert_eq!(open(&service, &plain).unwrap(), plain);

    // As `temps setup` saved it.
    let unmarked = json!({"token": service.encrypt_string("setup-token").unwrap()});
    assert_eq!(
        open(&service, &unmarked).unwrap(),
        json!({"token": "setup-token"})
    );

    // One level down, next to the time of the last ping.
    let tagged = json!({
        "GitHubApp": {"app_id": 1, "client_id": "c", "client_secret": "s", "private_key": "k",
                      "webhook_secret": "w"},
        "ping_received_at": "2026-12-01T00:00:00Z",
    });
    assert_eq!(open(&service, &tagged).unwrap(), tagged);
    let sealed = seal(&service, &tagged).unwrap();
    for field in ["client_secret", "private_key", "webhook_secret"] {
        let value = sealed["GitHubApp"][field].as_str().unwrap();
        assert!(value.starts_with(ENCRYPTED_PREFIX), "{field}");
    }
    assert_eq!(open(&service, &sealed).unwrap(), tagged);
}

/// Otherwise somebody who can enter a credential could have Temps open a stored
/// one, by entering the text it is stored as.
#[test]
fn an_entered_value_that_looks_encrypted_is_encrypted_again() {
    let service = encryption('a');
    let stored = seal(&service, &json!({"token": "secret"})).unwrap();
    let again = seal(&service, &stored).unwrap();
    assert_eq!(open(&service, &again).unwrap(), stored);
}

#[test]
fn a_value_of_another_key_is_named_and_never_used() {
    let stored = seal(
        &encryption('a'),
        &json!({"client_id": "client", "client_secret": "secret"}),
    )
    .unwrap();
    let other = encryption('b');
    let error = open(&other, &stored).unwrap_err();
    assert!(
        matches!(
            error,
            ProviderSecretError::Unreadable {
                field: "client_secret",
                ..
            }
        ),
        "{error}"
    );
    let value = stored["client_secret"].as_str().unwrap();
    assert!(!error.to_string().contains(value));

    let (readable, unreadable) = open_readable(&other, &stored);
    assert_eq!(unreadable, ["client_secret"]);
    assert_eq!(
        readable,
        json!({"client_id": "client", "client_secret": ""})
    );
}

/// What checks the encryption key, or replaces it, goes by that list.
#[test]
fn the_list_of_encrypted_columns_names_the_same_fields() {
    let Placement::Json(fields) = ENCRYPTED_COLUMNS
        .iter()
        .find(|column| (column.table, column.column) == ("git_providers", "auth_config"))
        .unwrap()
        .placement
    else {
        panic!("auth_config is a document");
    };
    let marked: BTreeSet<Vec<&str>> = fields
        .iter()
        .filter(|field| field.form == Form::Marked(ENCRYPTED_PREFIX))
        .map(|field| field.path.to_vec())
        .collect();
    let sealed: BTreeSet<Vec<&str>> = SECRET_FIELDS
        .iter()
        .flat_map(|field| [vec![*field], vec![ANY_KEY, *field]])
        .collect();
    assert_eq!(marked, sealed);
}
