// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Typed errors for receiving email.

use thiserror::Error;
use uuid::Uuid;

use crate::aws::AwsCallError;

#[derive(Error, Debug)]
pub enum InboundError {
    #[error("Receiving domain {id} not found")]
    DomainNotFound { id: i32 },

    /// Setup found receiving already set up for the domain (possibly by a
    /// request that raced this one) and the caller may only create.
    #[error(
        "Receiving domain {inbound_domain_id} ('{domain}') is already set up; running setup on it \
         again changes it and needs the email_domains:write permission"
    )]
    EditNotPermitted {
        inbound_domain_id: i32,
        domain: String,
    },

    /// The caller does not administer the instance and no link lets the
    /// project use the domain. An ID that does not exist is reported the same
    /// way, so the answer says nothing about which domains there are.
    #[error(
        "Project {project_id} may not add addresses on receiving domain {inbound_domain_id}: an \
         administrator must link the domain to the project first"
    )]
    DomainNotLinked {
        inbound_domain_id: i32,
        project_id: i32,
    },

    #[error("Email domain {domain_id} not found")]
    EmailDomainNotFound { domain_id: i32 },

    #[error("Email provider {provider_id} not found")]
    ProviderNotFound { provider_id: i32 },

    #[error("Receiving address {id} not found")]
    AddressNotFound { id: i32 },

    #[error("Received email {id} not found")]
    MessageNotFound { id: Uuid },

    #[error("Attachment {attachment_id} of received email {message_id} not found")]
    AttachmentNotFound {
        message_id: Uuid,
        attachment_id: i32,
    },

    #[error("Round-trip test {id} not found")]
    ProbeNotFound { id: Uuid },

    #[error("Project {project_id} not found")]
    ProjectNotFound { project_id: i32 },

    #[error("Address '{local_part}@{domain}' already exists")]
    AddressExists { domain: String, local_part: String },

    #[error("Domain '{domain}' already receives mail (receiving domain {existing_id})")]
    DomainAlreadyReceiving { domain: String, existing_id: i32 },

    #[error("Invalid {field}: {reason}")]
    Validation { field: &'static str, reason: String },

    /// Something setup needs is not in place; `reason` says what and how to
    /// fix it (verify the domain, set a public URL, use an SES provider).
    #[error("Receiving cannot be set up for '{domain}': {reason}")]
    Precondition { domain: String, reason: String },

    /// An AWS call failed during `step`. `detail` is AWS's own message; for
    /// AccessDenied it names the IAM action to grant.
    #[error("Setup step '{step}' failed for '{domain}': {detail}")]
    Aws {
        step: &'static str,
        domain: String,
        detail: String,
        access_denied: bool,
    },

    #[error("Could not read received message s3://{bucket}/{key}: {reason}")]
    MessageFetch {
        bucket: String,
        key: String,
        reason: String,
    },

    /// The sweep for messages without a notification could not list the
    /// bucket.
    #[error("Could not list the stored messages in s3://{bucket}: {reason}")]
    BucketList { bucket: String, reason: String },

    #[error(
        "Stored object s3://{bucket}/{key} does not start with the headers SES writes for \
         message {ses_message_id}, so it is not taken in"
    )]
    NotStoredBySes {
        bucket: String,
        key: String,
        ses_message_id: String,
    },

    /// Nothing SES wrote says who a stored message was for, and what the
    /// sender wrote is no proof.
    #[error(
        "SES did not record which address the stored message s3://{bucket}/{key} was sent to, so \
         no project was given it"
    )]
    RecipientUnknown { bucket: String, key: String },

    /// A stored message for an address created at about the same time. S3's
    /// clock says when the message came, this host's when the address was
    /// made, so which was first is not known.
    #[error(
        "Stored message s3://{bucket}/{key} arrived within {minutes} minutes of the creation of \
         receiving address {address_id}, so it may have been sent to someone who had the address \
         before; that address does not get it"
    )]
    AddressTooNew {
        bucket: String,
        key: String,
        address_id: i32,
        minutes: i64,
    },

    #[error("Invalid SES receipt notification: {reason}")]
    InvalidNotification { reason: String },

    #[error("Email provider error for provider {provider_id}: {source}")]
    Email {
        provider_id: i32,
        #[source]
        source: temps_email::EmailError,
    },

    #[error("Could not encode the email.received event for message {message_id}: {reason}")]
    EventEncoding {
        message_id: uuid::Uuid,
        reason: String,
    },

    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
}

impl InboundError {
    /// Wrap a failed AWS call with the setup step it belongs to.
    pub fn aws(step: &'static str, domain: &str, error: AwsCallError) -> Self {
        let access_denied = error.is_access_denied();
        let detail = if access_denied {
            format!(
                "{error}. Grant the IAM action {} to the provider's credentials and run setup again",
                error.operation
            )
        } else {
            error.to_string()
        };
        Self::Aws {
            step,
            domain: domain.to_string(),
            detail,
            access_denied,
        }
    }

    /// S3 did not list or read the bucket. A later run tries again, so one
    /// such failure is a warning; the last one, and any other, is an error.
    pub(crate) fn is_s3_failure(&self) -> bool {
        matches!(self, Self::MessageFetch { .. } | Self::BucketList { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_failure_of_s3_is_tried_again_quietly() {
        let (bucket, key) = ("mail".to_string(), "mail/1".to_string());
        assert!(InboundError::MessageFetch {
            bucket: bucket.clone(),
            key: key.clone(),
            reason: "timeout".to_string(),
        }
        .is_s3_failure());
        assert!(InboundError::BucketList {
            bucket: bucket.clone(),
            reason: "AccessDenied".to_string(),
        }
        .is_s3_failure());
        assert!(!InboundError::RecipientUnknown { bucket, key }.is_s3_failure());
        let database = InboundError::Database(sea_orm::DbErr::Custom("down".to_string()));
        assert!(!database.is_s3_failure());
    }

    #[test]
    fn access_denied_names_the_iam_action_to_grant() {
        let error = InboundError::aws(
            "create the receipt rule",
            "in.example.com",
            AwsCallError::new("ses:CreateReceiptRule", Some("AccessDenied"), "denied"),
        );
        let message = error.to_string();
        assert!(message.contains("create the receipt rule"), "{message}");
        assert!(message.contains("in.example.com"), "{message}");
        assert!(
            message.contains("Grant the IAM action ses:CreateReceiptRule"),
            "{message}"
        );
        assert!(matches!(
            error,
            InboundError::Aws {
                access_denied: true,
                ..
            }
        ));
    }

    #[test]
    fn other_aws_errors_keep_the_aws_message() {
        let error = InboundError::aws(
            "create the bucket",
            "in.example.com",
            AwsCallError::new("s3:CreateBucket", Some("BucketAlreadyExists"), "taken"),
        );
        assert!(error.to_string().contains("BucketAlreadyExists"));
        assert!(matches!(
            error,
            InboundError::Aws {
                access_denied: false,
                ..
            }
        ));
    }
}
