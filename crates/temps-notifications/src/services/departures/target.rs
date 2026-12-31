// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Where a provider's messages go, read from its configuration the way the
//! sender reads it. Two stored configurations can differ as JSON and still
//! deliver to the same place: a chat id written as a number or as text, a
//! topic left out or set to `null`, a host name in another case. Comparing
//! the stored JSON would report such an edit as a destination that was taken
//! away.

use crate::telegram::{deserialize_chat_id, TELEGRAM_PROVIDER_TYPE};
use serde::Deserialize;

/// The place a provider delivers to. Credentials, sender names and transport
/// options are not part of it: changing them does not move the destination.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum DeliveryTarget {
    /// A Telegram chat, and the forum topic inside it when one is set.
    Telegram {
        chat: TelegramChat,
        topic: Option<i64>,
    },
    /// The mail server messages are handed to.
    MailServer { host: String, port: u16 },
    /// The Cloudflare account messages are sent from.
    CloudflareAccount(String),
    /// The URL a webhook or a Slack incoming webhook posts to.
    Url(String),
}

/// A Telegram chat as the Bot API is asked for it: by number, or by the
/// public `@username`, which Telegram matches without regard to case.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TelegramChat {
    Id(i64),
    Username(String),
}

#[derive(Deserialize)]
struct TelegramTarget {
    #[serde(deserialize_with = "deserialize_chat_id")]
    chat_id: String,
    #[serde(default)]
    message_thread_id: Option<i64>,
}

#[derive(Deserialize)]
struct MailServerTarget {
    smtp_host: String,
    smtp_port: u16,
}

#[derive(Deserialize)]
struct CloudflareTarget {
    account_id: String,
}

#[derive(Deserialize)]
struct SlackTarget {
    webhook_url: String,
}

#[derive(Deserialize)]
struct WebhookTarget {
    url: String,
}

/// The same URL however it was typed: scheme and host in lower case, no
/// default port. Text that is not a URL is compared as written.
fn url_target(url: &str) -> DeliveryTarget {
    let url = url.trim();
    DeliveryTarget::Url(match reqwest::Url::parse(url) {
        Ok(parsed) => parsed.to_string(),
        Err(_) => url.to_string(),
    })
}

fn parsed<'a, T: Deserialize<'a>>(config: &'a serde_json::Value) -> Option<T> {
    T::deserialize(config).ok()
}

/// Where a provider of `provider_type` configured with `config` delivers.
/// `None` for a type whose destination fields are not known here and for a
/// configuration its sender could not read either: the caller then compares
/// the stored configuration itself.
pub(super) fn delivery_target(
    provider_type: &str,
    config: &serde_json::Value,
) -> Option<DeliveryTarget> {
    match provider_type {
        TELEGRAM_PROVIDER_TYPE => {
            let target: TelegramTarget = parsed(config)?;
            let chat = target.chat_id.trim();
            Some(DeliveryTarget::Telegram {
                chat: match chat.parse::<i64>() {
                    Ok(id) => TelegramChat::Id(id),
                    Err(_) => TelegramChat::Username(chat.to_lowercase()),
                },
                topic: target.message_thread_id,
            })
        }
        "email" => {
            let target: MailServerTarget = parsed(config)?;
            Some(DeliveryTarget::MailServer {
                host: target.smtp_host.trim().to_ascii_lowercase(),
                port: target.smtp_port,
            })
        }
        "cloudflare" => {
            let target: CloudflareTarget = parsed(config)?;
            Some(DeliveryTarget::CloudflareAccount(
                target.account_id.trim().to_string(),
            ))
        }
        // The webhook decides the channel; the stored `channel` is not sent.
        "slack" => parsed::<SlackTarget>(config).map(|target| url_target(&target.webhook_url)),
        "webhook" => parsed::<WebhookTarget>(config).map(|target| url_target(&target.url)),
        _ => None,
    }
}
