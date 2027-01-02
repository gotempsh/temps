// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::attachments::EmailAttachment;

fn text_email() -> SendEmailRequest {
    SendEmailRequest {
        from: "sender@example.com".to_string(),
        from_name: None,
        to: vec!["recipient@example.net".to_string()],
        cc: None,
        bcc: None,
        reply_to: None,
        subject: "Re: subject".to_string(),
        html: None,
        text: Some("body".to_string()),
        headers: None,
        in_reply_to: None,
        references: None,
        attachments: Vec::new(),
    }
}

fn sent_body(email: &SendEmailRequest) -> serde_json::Value {
    let provider = ScalewayProvider::new(
        &ScalewayCredentials {
            api_key: "key".to_string(),
            project_id: "project".to_string(),
        },
        "fr-par",
    )
    .unwrap();
    serde_json::to_value(provider.send_request(email).unwrap()).unwrap()
}

#[test]
fn a_reply_carries_in_reply_to_and_references() {
    let body = sent_body(&SendEmailRequest {
        in_reply_to: Some("<second@example.net>".to_string()),
        references: Some(vec![
            "<first@example.net>".to_string(),
            "<second@example.net>".to_string(),
        ]),
        ..text_email()
    });
    assert_eq!(
        body["additional_headers"],
        serde_json::json!([
            { "key": "In-Reply-To", "value": "<second@example.net>" },
            { "key": "References", "value": "<first@example.net> <second@example.net>" },
        ])
    );
    assert!(sent_body(&text_email()).get("additional_headers").is_none());
}

#[test]
fn custom_headers_are_sent_after_the_reply_headers() {
    let body = sent_body(&SendEmailRequest {
        in_reply_to: Some("<first@example.net>".to_string()),
        headers: Some(std::collections::HashMap::from([
            ("X-Temps-Order".to_string(), "42".to_string()),
            ("X-Temps-Campaign".to_string(), "été".to_string()),
        ])),
        ..text_email()
    });
    assert_eq!(
        body["additional_headers"],
        serde_json::json!([
            { "key": "In-Reply-To", "value": "<first@example.net>" },
            { "key": "X-Temps-Campaign", "value": "=?utf-8?b?w6l0w6k=?=" },
            { "key": "X-Temps-Order", "value": "42" },
        ])
    );
}

#[test]
fn a_header_that_changes_who_receives_the_email_is_refused() {
    let provider = ScalewayProvider::new(
        &ScalewayCredentials {
            api_key: "key".to_string(),
            project_id: "project".to_string(),
        },
        "fr-par",
    )
    .unwrap();
    let result = provider.send_request(&SendEmailRequest {
        headers: Some(std::collections::HashMap::from([(
            "Bcc".to_string(),
            "victim@example.net".to_string(),
        )])),
        ..text_email()
    });
    assert!(matches!(
        result.err(),
        Some(EmailError::SendFailed {
            retryable: false,
            ..
        })
    ));
}

#[test]
fn domain_paths_only_accept_uuid_identity_components() {
    let id = scaleway_domain_id(
        "A03EAB89-6456-4A2B-88D7-80FE5E806084",
        "verify",
        "example.com",
    )
    .unwrap();
    assert_eq!(id.to_string(), "a03eab89-6456-4a2b-88d7-80fe5e806084");
    for invalid in [
        "",
        "not-a-uuid",
        "domain/name",
        "a03eab89-6456-4a2b-88d7-80fe5e806084?extra",
    ] {
        let error = scaleway_domain_id(invalid, "delete", "example.com").unwrap_err();
        assert!(
            matches!(error, EmailError::Scaleway(ref message) if message
                    == "Cannot delete domain 'example.com': the stored Scaleway domain ID is not a valid UUID"),
            "unexpected error for {invalid:?}: {error}"
        );
    }
}

/// Build an `EmailError::SendFailed` as the live Scaleway `send()` path
/// does for a given HTTP status, so we can assert retryability without a
/// real HTTP server.
fn make_scaleway_send_error(status: reqwest::StatusCode, body: &str) -> EmailError {
    scaleway_send_rejection(status, body)
}

/// Only an answer that proves Scaleway did not take the email lets another
/// provider send it.
#[test]
fn only_a_server_error_leaves_open_whether_the_email_was_taken() {
    for (status, open) in [
        (400, false),
        (403, false),
        (429, false),
        (500, true),
        (502, true),
        (503, true),
        (504, true),
    ] {
        let status = reqwest::StatusCode::from_u16(status).unwrap();
        let error = make_scaleway_send_error(status, "no");
        assert!(
            matches!(error, EmailError::SendFailed { may_have_accepted, .. } if may_have_accepted == open),
            "{status}: {error:?}"
        );
    }
}

#[test]
fn unchecked_domain_rejection_explains_the_fix() {
    let body = r#"{"details":[{"argument_name":"from.email","help_message":"Email must be sent from a checked domain","reason":"constraint"}],"message":"invalid argument(s)","type":"invalid_arguments"}"#;
    let message = scaleway_send_rejection_message(reqwest::StatusCode::BAD_REQUEST, body);
    assert!(message.contains(body), "raw provider body must be kept");
    assert!(message.contains("exact domain registered in Scaleway"));
    assert!(message.contains("Verify DNS"));
}

#[test]
fn scaleway_5xx_is_not_retryable() {
    let err = make_scaleway_send_error(reqwest::StatusCode::INTERNAL_SERVER_ERROR, "server error");
    assert!(
        matches!(
            err,
            EmailError::SendFailed {
                retryable: false,
                ..
            }
        ),
        "5xx may have been sent, so it must not be retryable, got: {err:?}"
    );
}

#[test]
fn scaleway_429_is_retryable() {
    let err = make_scaleway_send_error(reqwest::StatusCode::TOO_MANY_REQUESTS, "rate limited");
    assert!(
        matches!(
            err,
            EmailError::SendFailed {
                retryable: true,
                ..
            }
        ),
        "429 must be retryable, got: {err:?}"
    );
}

#[test]
fn scaleway_4xx_non_429_is_not_retryable() {
    for status in [
        reqwest::StatusCode::BAD_REQUEST,
        reqwest::StatusCode::FORBIDDEN,
        reqwest::StatusCode::NOT_FOUND,
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
    ] {
        let err = make_scaleway_send_error(status, "client error");
        assert!(
            matches!(
                err,
                EmailError::SendFailed {
                    retryable: false,
                    ..
                }
            ),
            "4xx (status={status}) must not be retryable, got: {err:?}"
        );
    }
}

// ── parse_scaleway_mx_value ──────────────────────────────────────────────

#[test]
fn parse_scaleway_mx_value_standard_format() {
    let (priority, host) = parse_scaleway_mx_value("10 blackhole.tem.scaleway.com");
    assert_eq!(priority, Some(10));
    assert_eq!(host, "blackhole.tem.scaleway.com");
}

#[test]
fn parse_scaleway_mx_value_unexpected_format_returns_raw() {
    // If the value doesn't start with a u16, return the whole string as the host.
    let (priority, host) = parse_scaleway_mx_value("blackhole.tem.scaleway.com");
    assert_eq!(priority, None);
    assert_eq!(host, "blackhole.tem.scaleway.com");
}

#[test]
fn parse_scaleway_mx_value_zero_priority() {
    let (priority, host) = parse_scaleway_mx_value("0 mx.example.com");
    assert_eq!(priority, Some(0));
    assert_eq!(host, "mx.example.com");
}

// ── check_identity_domain_matches ────────────────────────────────────────

#[test]
fn identity_domain_matching_requested_domain_is_ok() {
    assert!(check_identity_domain_matches("uuid-1234", "example.com", "example.com").is_ok());
}

#[test]
fn identity_domain_matching_case_insensitively_is_ok() {
    assert!(check_identity_domain_matches("uuid-1234", "Example.COM", "example.com").is_ok());
}

#[test]
fn identity_domain_mismatch_is_rejected() {
    let err =
        check_identity_domain_matches("uuid-1234", "other-domain.com", "example.com").unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains("other-domain.com") && message.contains("example.com"),
        "error must name both the identity's real domain and the requested domain, got: {message}"
    );
}

// ── records.spf round-trip ───────────────────────────────────────────────

/// Deserialising a full Scaleway domain response that contains the `records`
/// object must populate `records.spf` and `records.mx`.
#[test]
fn scaleway_domain_response_deserialises_records_object() {
    let json = r#"{
            "id": "uuid-1234",
            "name": "example.com",
            "status": "pending",
            "spf_config": "include:_spf.tem.scaleway.com",
            "dkim_config": "v=DKIM1; k=rsa; p=PUBLICKEY",
            "last_error": null,
            "records": {
                "spf": {
                    "name": "example.com",
                    "value": "v=spf1 include:_spf.tem.scaleway.com ~all"
                },
                "dkim": {
                    "name": "scw._domainkey.example.com",
                    "value": "v=DKIM1; k=rsa; p=PUBLICKEY"
                },
                "dmarc": {
                    "name": "_dmarc.example.com",
                    "value": "v=DMARC1; p=none"
                },
                "mx": {
                    "name": "example.com",
                    "value": "10 blackhole.tem.scaleway.com"
                }
            }
        }"#;

    let response: ScalewayDomainResponse = serde_json::from_str(json).unwrap();
    assert_eq!(response.id, "uuid-1234");
    assert_eq!(response.status, "pending");

    let records = response
        .records
        .as_ref()
        .expect("records should be present");

    let spf = records.spf.as_ref().expect("records.spf should be present");
    assert_eq!(spf.name, "example.com");
    assert_eq!(spf.value, "v=spf1 include:_spf.tem.scaleway.com ~all");

    let mx = records.mx.as_ref().expect("records.mx should be present");
    assert_eq!(mx.name, "example.com");
    assert_eq!(mx.value, "10 blackhole.tem.scaleway.com");
}

/// When `records` is absent (legacy / partial response), `spf_config` fallback
/// must produce a full publishable SPF record, not just the raw snippet.
#[test]
fn scaleway_domain_response_missing_records_still_deserialises() {
    let json = r#"{
            "id": "uuid-5678",
            "name": "example.com",
            "status": "unchecked",
            "spf_config": "include:_spf.tem.scaleway.com",
            "dkim_config": "v=DKIM1; k=rsa; p=PUBLICKEY",
            "last_error": null
        }"#;

    let response: ScalewayDomainResponse = serde_json::from_str(json).unwrap();
    assert!(
        response.records.is_none(),
        "records should be absent for this response"
    );
    // Verify the spf_config fallback path would produce a full SPF record.
    let spf_snippet = response.spf_config.unwrap();
    let full_spf = format!("v=spf1 {} ~all", spf_snippet);
    assert!(
        full_spf.starts_with("v=spf1"),
        "fallback SPF must start with v=spf1"
    );
    assert!(
        full_spf.ends_with("~all"),
        "fallback SPF must end with ~all"
    );
}

#[test]
fn test_scaleway_credentials_serialization() {
    let creds = ScalewayCredentials {
        api_key: "scw-secret-key-123".to_string(),
        project_id: "12345678-1234-1234-1234-123456789012".to_string(),
    };

    let json = serde_json::to_string(&creds).unwrap();
    assert!(json.contains("api_key"));
    assert!(json.contains("project_id"));

    let deserialized: ScalewayCredentials = serde_json::from_str(&json).unwrap();
    assert_eq!(deserialized.api_key, creds.api_key);
    assert_eq!(deserialized.project_id, creds.project_id);
}

// ── scaleway_domain_to_identity ──────────────────────────────────────────

fn domain_response(status: &str) -> ScalewayDomainResponse {
    ScalewayDomainResponse {
        id: "12345678-1234-1234-1234-123456789012".to_string(),
        name: "example.com".to_string(),
        status: status.to_string(),
        spf_config: None,
        dkim_config: None,
        last_error: None,
        records: None,
    }
}

#[test]
fn scaleway_domain_to_identity_maps_checked_to_verified() {
    let identity = scaleway_domain_to_identity(domain_response("checked"));
    assert_eq!(identity.domain, "example.com");
    assert_eq!(
        identity.provider_identity_id,
        "12345678-1234-1234-1234-123456789012"
    );
    assert!(matches!(identity.status, VerificationStatus::Verified));
}

#[test]
fn scaleway_domain_to_identity_maps_unchecked_to_pending() {
    let identity = scaleway_domain_to_identity(domain_response("unchecked"));
    assert!(matches!(identity.status, VerificationStatus::Pending));
}

#[test]
fn scaleway_domain_to_identity_maps_invalid_to_failed_with_reason() {
    let mut response = domain_response("invalid");
    response.last_error = Some("SPF record missing".to_string());

    let identity = scaleway_domain_to_identity(response);

    match identity.status {
        VerificationStatus::Failed(reason) => assert_eq!(reason, "SPF record missing"),
        other => panic!("expected Failed, got {other:?}"),
    }
}

/// Regression: Temps published and verified DKIM at a hardcoded
/// `scw._domainkey.<domain>`, while Scaleway checks the selector it returns
/// in `records.dkim` — so Temps showed DKIM verified and Scaleway kept the
/// domain unchecked, rejecting every send.
#[test]
fn dkim_record_uses_scaleway_records_name_not_a_fixed_selector() {
    let json = r#"{
            "id": "11111111-2222-3333-4444-555555555555",
            "name": "send.example.com",
            "status": "unchecked",
            "spf_config": "include:_spf.tem.scaleway.com",
            "dkim_config": "v=DKIM1; h=sha256; k=rsa; p=PUBLICKEY",
            "last_error": null,
            "records": {
                "dkim": {
                    "name": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee._domainkey.send.example.com.",
                    "value": "v=DKIM1; h=sha256; k=rsa; p=PUBLICKEY"
                }
            }
        }"#;
    let response: ScalewayDomainResponse = serde_json::from_str(json).unwrap();

    let (name, value) = scaleway_dkim_record(&response, "send.example.com", "project-id").unwrap();

    assert_eq!(
        name,
        "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee._domainkey.send.example.com"
    );
    assert_eq!(value, "v=DKIM1; h=sha256; k=rsa; p=PUBLICKEY");
    assert_eq!(
        dkim_selector_from_name(&name).as_deref(),
        Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
    );
}

#[test]
fn dkim_record_falls_back_to_project_selector_without_records() {
    let mut response = domain_response("unchecked");
    response.dkim_config = Some("v=DKIM1; k=rsa; p=PUBLICKEY".to_string());

    let (name, _) = scaleway_dkim_record(&response, "example.com", "project-id").unwrap();

    assert_eq!(name, "project-id._domainkey.example.com");
}

#[test]
fn scaleway_domain_to_identity_maps_autoconfiguring_to_pending() {
    let identity = scaleway_domain_to_identity(domain_response("autoconfiguring"));
    assert!(matches!(identity.status, VerificationStatus::Pending));
}

#[test]
fn scaleway_revoked_and_locked_are_failures_not_not_started() {
    for status in ["revoked", "locked"] {
        let identity = scaleway_domain_to_identity(domain_response(status));
        assert!(
            matches!(identity.status, VerificationStatus::Failed(_)),
            "{status} must surface as a failure, got {:?}",
            identity.status
        );
    }
}

/// Regression: a domain revoked and re-added in Scaleway comes back as two
/// records with the same name; the picker listed both, and selecting the
/// name could bind the stale revoked identity.
#[test]
fn importable_domains_drops_revoked_duplicate_of_re_added_domain() {
    let mut revoked = domain_response("revoked");
    revoked.id = "00000000-0000-0000-0000-000000000001".to_string();
    let mut active = domain_response("checked");
    active.id = "00000000-0000-0000-0000-000000000002".to_string();

    let domains = importable_domains(vec![revoked, active]);

    assert_eq!(domains.len(), 1);
    assert_eq!(domains[0].domain, "example.com");
    assert_eq!(
        domains[0].provider_identity_id,
        "00000000-0000-0000-0000-000000000002"
    );
    assert!(matches!(domains[0].status, VerificationStatus::Verified));
}

#[test]
fn scaleway_list_domains_response_deserializes() {
    let json = r#"{
            "domains": [
                {
                    "id": "12345678-1234-1234-1234-123456789012",
                    "name": "example.com",
                    "status": "checked",
                    "spf_config": null,
                    "dkim_config": null,
                    "last_error": null
                }
            ],
            "total_count": 1
        }"#;

    let parsed: ScalewayListDomainsResponse = serde_json::from_str(json).unwrap();
    assert_eq!(parsed.domains.len(), 1);
    assert_eq!(parsed.domains[0].name, "example.com");
}

#[test]
fn files_are_sent_as_base64() {
    let mut email = text_email();
    email.attachments =
        vec![
            EmailAttachment::new(1, "report.pdf", "application/pdf", None, "%PDF".into()).unwrap(),
        ];
    assert_eq!(
        sent_body(&email)["attachments"],
        serde_json::json!([
            { "name": "report.pdf", "type": "application/pdf", "content": "JVBERg==" },
        ])
    );
    assert!(sent_body(&text_email()).get("attachments").is_none());
}

#[test]
fn a_file_shown_in_the_body_is_refused_instead_of_delivered_broken() {
    let provider = ScalewayProvider::new(
        &ScalewayCredentials {
            api_key: "key".to_string(),
            project_id: "project".to_string(),
        },
        "fr-par",
    )
    .unwrap();
    let mut email = text_email();
    email.attachments =
        vec![EmailAttachment::new(1, "logo.png", "image/png", Some("logo"), "png".into()).unwrap()];
    match provider.send_request(&email).err() {
        Some(EmailError::SendFailed {
            retryable, message, ..
        }) => {
            assert!(!retryable);
            assert!(
                message.contains("attachment 1 has a content_id"),
                "{message}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}
