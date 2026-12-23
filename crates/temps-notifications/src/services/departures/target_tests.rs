// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A provider saved again with the same destination written another way is
//! not a destination that was taken away; one that really moved still is.

use super::target::{delivery_target, DeliveryTarget, TelegramChat};
use super::*;
use serde_json::json;

fn departed(provider_type: &str, before: serde_json::Value, after: serde_json::Value) -> bool {
    departed_destination(provider_type, &before, Some(&after)).is_some()
}

#[test]
fn a_telegram_chat_written_another_way_is_the_same_chat() {
    let stored = json!({"bot_token": "1:a", "chat_id": "-1001234567890"});
    for same in [
        json!({"bot_token": "1:a", "chat_id": -1001234567890_i64}),
        json!({"bot_token": "1:a", "chat_id": "-1001234567890", "message_thread_id": null}),
        json!({"bot_token": "1:a", "chat_id": " -1001234567890 "}),
        json!({"bot_token": "2:b", "chat_id": -1001234567890_i64, "message_thread_id": null}),
    ] {
        assert!(
            !departed(TELEGRAM_PROVIDER_TYPE, stored.clone(), same.clone()),
            "{same} is the chat of {stored}"
        );
        assert!(
            !departed(TELEGRAM_PROVIDER_TYPE, same.clone(), stored.clone()),
            "{stored} is the chat of {same}"
        );
    }
    assert!(!departed(
        TELEGRAM_PROVIDER_TYPE,
        json!({"bot_token": "1:a", "chat_id": "@Ops_Channel"}),
        json!({"bot_token": "1:a", "chat_id": "@ops_channel"}),
    ));
}

#[test]
fn another_telegram_chat_or_topic_is_another_destination() {
    let stored = json!({"bot_token": "1:a", "chat_id": "-100", "message_thread_id": 7});
    for moved in [
        json!({"bot_token": "1:a", "chat_id": "-200", "message_thread_id": 7}),
        json!({"bot_token": "1:a", "chat_id": -100, "message_thread_id": 8}),
        json!({"bot_token": "1:a", "chat_id": -100, "message_thread_id": null}),
        json!({"bot_token": "1:a", "chat_id": -100}),
        json!({"bot_token": "1:a", "chat_id": "@ops_channel", "message_thread_id": 7}),
    ] {
        assert_eq!(
            departed_destination(TELEGRAM_PROVIDER_TYPE, &stored, Some(&moved)),
            Some(stored.clone()),
            "{moved} is not where {stored} goes"
        );
    }
}

#[test]
fn a_mail_server_or_account_written_another_way_is_the_same_one() {
    let mail = |host: &str| json!({"smtp_host": host, "smtp_port": 587, "to_addresses": ["ops@example.test"]});
    assert!(!departed(
        "email",
        mail("smtp.example.test"),
        mail(" SMTP.Example.test ")
    ));
    assert!(departed(
        "email",
        mail("smtp.example.test"),
        mail("mail.example.test")
    ));
    let mut other_port = mail("smtp.example.test");
    other_port["smtp_port"] = json!(2525);
    assert!(departed("email", mail("smtp.example.test"), other_port));

    let account = |id: &str| json!({"account_id": id, "to_addresses": ["ops@example.test"]});
    assert!(!departed(
        "cloudflare",
        account("abc123"),
        account(" abc123 ")
    ));
    assert!(departed("cloudflare", account("abc123"), account("def456")));
}

#[test]
fn a_url_written_another_way_is_the_same_url() {
    let hook = |url: &str| json!({ "url": url });
    assert!(!departed(
        "webhook",
        hook("https://hooks.example.test/a"),
        hook(" HTTPS://Hooks.Example.test:443/a ")
    ));
    // A path is matched as written: servers tell its cases apart.
    assert!(departed(
        "webhook",
        hook("https://hooks.example.test/a"),
        hook("https://hooks.example.test/A")
    ));
    assert!(departed(
        "webhook",
        hook("https://hooks.example.test/a"),
        hook("https://hooks.example.test/a?team=2")
    ));
    let slack = |url: &str| json!({"webhook_url": url, "channel": "#ops"});
    assert!(!departed(
        "slack",
        slack("https://hooks.example.test/s"),
        slack("https://HOOKS.example.test/s")
    ));
    assert!(departed(
        "slack",
        slack("https://hooks.example.test/s"),
        slack("https://hooks.example.test/t")
    ));
}

/// A configuration the sender could not read is compared as it is stored, on
/// the fields that name its destination.
#[test]
fn an_unreadable_configuration_is_compared_as_stored() {
    assert_eq!(delivery_target("webhook", &json!({"url": 7})), None);
    assert_eq!(delivery_target("pager", &json!({"a": 1})), None);
    assert!(!departed("webhook", json!({"url": 7}), json!({"url": 7})));
    assert!(departed("webhook", json!({"url": 7}), json!({"url": 8})));
    assert_eq!(
        delivery_target(TELEGRAM_PROVIDER_TYPE, &json!({"chat_id": 42})),
        Some(DeliveryTarget::Telegram {
            chat: TelegramChat::Id(42),
            topic: None
        })
    );
}
