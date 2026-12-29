// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The SES receipt notification SNS delivers for each received message.
//!
//! With an S3 action, SES writes the raw message to the bucket and publishes
//! this JSON (without the content) to the action's topic. Only the fields
//! Temps uses are modelled; unknown fields are ignored.

use serde::Deserialize;

use crate::error::InboundError;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptNotification {
    pub notification_type: String,
    pub mail: ReceiptMail,
    pub receipt: Option<Receipt>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptMail {
    pub message_id: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub common_headers: Option<CommonHeaders>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CommonHeaders {
    #[serde(default)]
    pub from: Vec<String>,
    #[serde(default)]
    pub subject: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    #[serde(default)]
    pub timestamp: Option<String>,
    /// The recipients this rule matched: only addresses on the receiving
    /// domain, unlike `mail.destination`, which lists every `To`/`Cc`.
    #[serde(default)]
    pub recipients: Vec<String>,
    #[serde(default)]
    pub spam_verdict: Option<Verdict>,
    #[serde(default)]
    pub virus_verdict: Option<Verdict>,
    #[serde(default)]
    pub spf_verdict: Option<Verdict>,
    #[serde(default)]
    pub dkim_verdict: Option<Verdict>,
    #[serde(default)]
    pub dmarc_verdict: Option<Verdict>,
    pub action: ReceiptAction,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Verdict {
    pub status: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptAction {
    #[serde(rename = "type")]
    pub action_type: String,
    #[serde(default)]
    pub topic_arn: Option<String>,
    #[serde(default)]
    pub bucket_name: Option<String>,
    #[serde(default)]
    pub object_key: Option<String>,
}

/// What ingest needs from one notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedMail {
    pub ses_message_id: String,
    pub topic_arn: String,
    pub bucket: String,
    pub key: String,
    pub recipients: Vec<String>,
    pub envelope_from: Option<String>,
    pub header_from: Option<String>,
    pub subject: Option<String>,
    pub spam_verdict: Option<String>,
    pub virus_verdict: Option<String>,
    pub spf_verdict: Option<String>,
    pub dkim_verdict: Option<String>,
    pub dmarc_verdict: Option<String>,
    pub received_at: chrono::DateTime<chrono::Utc>,
}

/// Object SES writes when a rule with an S3 action is created, to check it
/// can write to the bucket. It is not mail.
pub const SETUP_NOTIFICATION_KEY: &str = "AMAZON_SES_SETUP_NOTIFICATION";

/// The outcome of reading one notification body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedNotification {
    Mail(Box<ReceivedMail>),
    /// SES' own setup check, or a notification type other than `Received`.
    Ignored {
        reason: String,
    },
}

fn verdict(v: &Option<Verdict>) -> Option<String> {
    v.as_ref().map(|v| v.status.clone())
}

fn timestamp(value: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    value
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&chrono::Utc))
}

/// The message a notification is about, or `None` when it is not one Temps
/// can read.
pub fn notified_message_id(body: &str) -> Option<String> {
    let notification: ReceiptNotification = serde_json::from_str(body).ok()?;
    Some(notification.mail.message_id)
}

/// Parse the `Message` field of an SNS notification.
pub fn parse_notification(body: &str) -> Result<ParsedNotification, InboundError> {
    let notification: ReceiptNotification =
        serde_json::from_str(body).map_err(|e| InboundError::InvalidNotification {
            reason: format!("not an SES receipt notification: {e}"),
        })?;
    if notification.notification_type != "Received" {
        return Ok(ParsedNotification::Ignored {
            reason: format!("notification type '{}'", notification.notification_type),
        });
    }
    let receipt = notification
        .receipt
        .ok_or_else(|| InboundError::InvalidNotification {
            reason: format!(
                "Received notification for message {} has no receipt",
                notification.mail.message_id
            ),
        })?;
    if receipt.action.action_type != "S3" {
        return Ok(ParsedNotification::Ignored {
            reason: format!(
                "action type '{}' (Temps' rule uses an S3 action)",
                receipt.action.action_type
            ),
        });
    }
    let missing = |field: &str| InboundError::InvalidNotification {
        reason: format!(
            "S3 receipt for message {} has no {field}",
            notification.mail.message_id
        ),
    };
    let bucket = receipt
        .action
        .bucket_name
        .clone()
        .ok_or_else(|| missing("bucketName"))?;
    let key = receipt
        .action
        .object_key
        .clone()
        .ok_or_else(|| missing("objectKey"))?;
    if key.ends_with(SETUP_NOTIFICATION_KEY) {
        return Ok(ParsedNotification::Ignored {
            reason: "SES setup notification".to_string(),
        });
    }
    let topic_arn = receipt
        .action
        .topic_arn
        .clone()
        .ok_or_else(|| missing("topicArn"))?;
    if receipt.recipients.is_empty() {
        return Err(missing("recipients"));
    }
    let headers = notification.mail.common_headers.unwrap_or_default();
    let received_at = timestamp(receipt.timestamp.as_deref())
        .or_else(|| timestamp(notification.mail.timestamp.as_deref()))
        .unwrap_or_else(chrono::Utc::now);

    Ok(ParsedNotification::Mail(Box::new(ReceivedMail {
        ses_message_id: notification.mail.message_id,
        topic_arn,
        bucket,
        key,
        recipients: receipt
            .recipients
            .iter()
            .map(|r| r.trim().to_ascii_lowercase())
            .collect(),
        envelope_from: notification.mail.source,
        header_from: headers.from.into_iter().next(),
        subject: headers.subject,
        spam_verdict: verdict(&receipt.spam_verdict),
        virus_verdict: verdict(&receipt.virus_verdict),
        spf_verdict: verdict(&receipt.spf_verdict),
        dkim_verdict: verdict(&receipt.dkim_verdict),
        dmarc_verdict: verdict(&receipt.dmarc_verdict),
        received_at,
    })))
}

#[cfg(test)]
pub(crate) mod fixtures {
    use std::sync::LazyLock;

    use chrono::{DateTime, Duration, SubsecRound, Utc};

    /// When every fixture message was received: a minute before the test
    /// process started, so it stays inside the "last N days" windows and the
    /// retention periods whatever day the tests run. One value per process,
    /// because tests rely on messages sharing it.
    static RECEIVED_AT: LazyLock<DateTime<Utc>> =
        LazyLock::new(|| (Utc::now() - Duration::minutes(1)).trunc_subsecs(3));

    pub fn received_at() -> DateTime<Utc> {
        *RECEIVED_AT
    }

    /// A receipt notification shaped like the ones SES publishes for an S3
    /// action. Identifiers are generated, not captured.
    pub fn receipt_json(
        message_id: &str,
        recipients: &[&str],
        bucket: &str,
        key: &str,
        topic_arn: &str,
    ) -> String {
        serde_json::json!({
            "notificationType": "Received",
            "mail": {
                "timestamp": received_at() - Duration::seconds(1),
                "source": "bounce@sender.example.net",
                "messageId": message_id,
                "destination": recipients,
                "headersTruncated": false,
                "commonHeaders": {
                    "from": ["Sender Name <sender@sender.example.net>"],
                    "to": recipients,
                    "subject": "Your verification code"
                }
            },
            "receipt": {
                "timestamp": received_at(),
                "processingTimeMillis": 420,
                "recipients": recipients,
                "spamVerdict": {"status": "PASS"},
                "virusVerdict": {"status": "PASS"},
                "spfVerdict": {"status": "PASS"},
                "dkimVerdict": {"status": "PASS"},
                "dmarcVerdict": {"status": "PASS"},
                "action": {
                    "type": "S3",
                    "topicArn": topic_arn,
                    "bucketName": bucket,
                    "objectKeyPrefix": "in.example.com/",
                    "objectKey": key
                }
            }
        })
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOPIC: &str = "arn:aws:sns:us-east-1:123456789012:temps-email-inbound-1";

    #[test]
    fn s3_receipt_yields_location_recipients_and_verdicts() {
        let body = fixtures::receipt_json(
            "m-1",
            &["Support@In.Example.com"],
            "bucket-a",
            "in.example.com/m-1",
            TOPIC,
        );
        let ParsedNotification::Mail(mail) = parse_notification(&body).unwrap() else {
            panic!("expected mail");
        };
        assert_eq!(mail.ses_message_id, "m-1");
        assert_eq!(mail.bucket, "bucket-a");
        assert_eq!(mail.key, "in.example.com/m-1");
        assert_eq!(mail.topic_arn, TOPIC);
        assert_eq!(mail.recipients, ["support@in.example.com"]);
        assert_eq!(mail.spam_verdict.as_deref(), Some("PASS"));
        assert_eq!(mail.subject.as_deref(), Some("Your verification code"));
        assert_eq!(mail.received_at, fixtures::received_at());
    }

    #[test]
    fn setup_notification_object_is_ignored() {
        let body = fixtures::receipt_json(
            "m-2",
            &["a@in.example.com"],
            "bucket-a",
            "in.example.com/AMAZON_SES_SETUP_NOTIFICATION",
            TOPIC,
        );
        assert!(matches!(
            parse_notification(&body).unwrap(),
            ParsedNotification::Ignored { .. }
        ));
    }

    #[test]
    fn non_received_types_are_ignored() {
        let body = r#"{"notificationType":"Bounce","mail":{"messageId":"m-3"}}"#;
        assert!(matches!(
            parse_notification(body).unwrap(),
            ParsedNotification::Ignored { .. }
        ));
    }

    #[test]
    fn missing_object_key_is_an_error_naming_the_message() {
        let mut value: serde_json::Value = serde_json::from_str(&fixtures::receipt_json(
            "m-4",
            &["a@in.example.com"],
            "b",
            "k",
            TOPIC,
        ))
        .unwrap();
        value["receipt"]["action"]
            .as_object_mut()
            .unwrap()
            .remove("objectKey");
        let error = parse_notification(&value.to_string()).unwrap_err();
        assert!(error.to_string().contains("m-4"), "{error}");
        assert!(error.to_string().contains("objectKey"), "{error}");
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(parse_notification("{}").is_err());
        assert!(parse_notification("not json").is_err());
    }
}
