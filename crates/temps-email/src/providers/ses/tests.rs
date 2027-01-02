// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;

/// Serve one canned AWS error response on loopback and return its base URL.
///
/// `SesCredentials::endpoint_url` exists for LocalStack, which makes the
/// real SDK error-parsing path reachable in a unit test: the SDK sees a
/// genuine AWS error shape rather than a hand-built error value.
async fn serve_one_aws_error(status_line: &str, error_type: &str) -> (String, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let port = listener.local_addr().expect("local addr").port();

    let handle = tokio::spawn({
        let status_line = status_line.to_string();
        let error_type = error_type.to_string();
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                // Read just enough of the request that the client is not
                // writing into a closed socket when we reply.
                let mut discard = [0_u8; 4096];
                let _ = stream.read(&mut discard).await;

                let body = format!(
                        "{{\"__type\":\"{error_type}\",\"message\":\"The security token included in the request is invalid.\"}}"
                    );
                let response = format!(
                    "HTTP/1.1 {status_line}\r\n\
                         content-type: application/json\r\n\
                         x-amzn-errortype: {error_type}\r\n\
                         x-amzn-requestid: 00000000-0000-0000-0000-000000000000\r\n\
                         content-length: {}\r\n\
                         connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            }
        }
    });

    (format!("http://127.0.0.1:{port}"), handle)
}

/// Accept one `SendEmail` call and return its JSON body.
async fn capture_send(
    email: &SendEmailRequest,
) -> (Result<SendEmailResponse, EmailError>, serde_json::Value) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            let (head, body) = loop {
                let mut chunk = [0_u8; 16 * 1024];
                let read = stream.read(&mut chunk).await.expect("read the request");
                assert!(read > 0, "the request ended early");
                request.extend_from_slice(&chunk[..read]);
                let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map_or(0, |value| value.trim().parse().expect("content-length"));
                if request.len() >= end + 4 + length {
                    break (head, request[end + 4..].to_vec());
                }
            };
            let answer = br#"{"MessageId":"ses-1"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n",
                answer.len()
            );
            stream.write_all(response.as_bytes()).await.expect("answer");
            stream.write_all(answer).await.expect("answer");
            // The provider creates its configuration set first.
            if head.starts_with("post /v2/email/outbound-emails") {
                return serde_json::from_slice(&body).expect("a JSON body");
            }
        }
    });
    let provider = SesProvider::new(
        &SesCredentials {
            access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
            secret_access_key: "secret".to_string(),
            endpoint_url: Some(endpoint),
        },
        "eu-west-1",
    )
    .await
    .expect("build the provider");
    let result = provider.send(email).await;
    (result, server.await.expect("the stand-in server"))
}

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

#[tokio::test]
async fn a_reply_carries_in_reply_to_and_references() {
    let (result, body) = capture_send(&SendEmailRequest {
        in_reply_to: Some("<second@example.net>".to_string()),
        references: Some(vec![
            "<first@example.net>".to_string(),
            "<second@example.net>".to_string(),
        ]),
        ..text_email()
    })
    .await;

    assert_eq!(result.expect("sent").message_id, "ses-1");
    assert_eq!(
        body["Content"]["Simple"]["Headers"],
        serde_json::json!([
            { "Name": "In-Reply-To", "Value": "<second@example.net>" },
            { "Name": "References", "Value": "<first@example.net> <second@example.net>" },
        ])
    );
}

#[tokio::test]
async fn custom_headers_are_sent_after_the_reply_headers() {
    let (result, body) = capture_send(&SendEmailRequest {
        in_reply_to: Some("<first@example.net>".to_string()),
        headers: Some(std::collections::HashMap::from([
            ("X-Temps-Order".to_string(), "42".to_string()),
            ("X-Temps-Campaign".to_string(), "été".to_string()),
            ("X-Temps-Empty".to_string(), String::new()),
        ])),
        ..text_email()
    })
    .await;

    assert_eq!(result.expect("sent").message_id, "ses-1");
    assert_eq!(
        body["Content"]["Simple"]["Headers"],
        serde_json::json!([
            { "Name": "In-Reply-To", "Value": "<first@example.net>" },
            { "Name": "X-Temps-Campaign", "Value": "=?utf-8?b?w6l0w6k=?=" },
            { "Name": "X-Temps-Order", "Value": "42" },
        ])
    );
}

#[test]
fn a_header_ses_would_refuse_is_named_before_any_request() {
    let with = |name: &str, value: String| SendEmailRequest {
        headers: Some(std::collections::HashMap::from([(name.to_string(), value)])),
        ..text_email()
    };
    let name = "X-Temps-Trace";
    assert!(ses_headers(&with(name, "x".repeat(996 - name.len()))).is_ok());
    for (email, expected) in [
        (with(name, "x".repeat(997 - name.len())), name),
        (
            with(&format!("X-Temps-{}", "a".repeat(119)), "1".to_string()),
            "X-Temps-aaa",
        ),
        (with("Bcc", "victim@example.net".to_string()), "not allowed"),
    ] {
        match ses_headers(&email) {
            Err(EmailError::SendFailed {
                retryable: false,
                message,
                ..
            }) => assert!(message.contains(expected), "{message}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
}

#[test]
fn an_empty_header_is_left_out_however_long_its_name() {
    let email = SendEmailRequest {
        headers: Some(std::collections::HashMap::from([(
            format!("X-Temps-{}", "a".repeat(200)),
            String::new(),
        )])),
        ..text_email()
    };
    assert!(ses_headers(&email).expect("accepted").is_empty());
}

#[test]
fn a_value_too_long_once_encoded_is_refused() {
    // 800 bytes fit as they are, but not as encoded words.
    let email = SendEmailRequest {
        headers: Some(std::collections::HashMap::from([(
            "X-Temps-Note".to_string(),
            "é".repeat(400),
        )])),
        ..text_email()
    };
    let refusal = ses_headers(&email).expect_err("too long").to_string();
    assert!(refusal.contains("X-Temps-Note"), "{refusal}");
}

#[test]
fn more_headers_than_ses_accepts_are_refused_before_any_request() {
    let reply_with = |custom: usize| {
        let mut headers: std::collections::HashMap<_, _> = (0..custom)
            .map(|n| (format!("X-Temps-{n}"), "1".to_string()))
            .collect();
        // Left out of the message, so it does not count.
        headers.insert("X-Temps-Empty".to_string(), String::new());
        SendEmailRequest {
            in_reply_to: Some("<first@example.net>".to_string()),
            references: Some(vec!["<first@example.net>".to_string()]),
            headers: Some(headers),
            ..text_email()
        }
    };
    assert_eq!(ses_headers(&reply_with(13)).expect("accepted").len(), 15);
    match ses_headers(&reply_with(14)) {
        Err(EmailError::SendFailed {
            retryable: false,
            message,
            ..
        }) => assert!(message.contains("16 headers"), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn an_email_that_answers_nothing_sends_no_headers() {
    let (_, body) = capture_send(&text_email()).await;
    let simple = &body["Content"]["Simple"];
    assert!(simple.get("Headers").is_none(), "{body}");
    assert!(simple.get("Attachments").is_none(), "{body}");
}

#[tokio::test]
async fn files_are_sent_with_their_type_and_an_encoding_that_keeps_every_byte() {
    let mut email = text_email();
    email.html = Some("<img src=\"cid:logo\">".to_string());
    email.attachments = vec![
        EmailAttachment::new(1, "report.pdf", "application/pdf", None, "%PDF".into())
            .expect("a file"),
        EmailAttachment::new(2, "logo.png", "image/png", Some("logo"), "png".into())
            .expect("a file"),
    ];
    let (result, body) = capture_send(&email).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        body["Content"]["Simple"]["Attachments"],
        serde_json::json!([
            {
                "RawContent": "JVBERg==",
                "ContentDisposition": "ATTACHMENT",
                "FileName": "report.pdf",
                "ContentTransferEncoding": "BASE64",
                "ContentType": "application/pdf",
            },
            {
                "RawContent": "cG5n",
                "ContentDisposition": "INLINE",
                "FileName": "logo.png",
                "ContentId": "logo",
                "ContentTransferEncoding": "BASE64",
                "ContentType": "image/png",
            },
        ])
    );

    // Without HTML nothing shows the image, so it must not be hidden.
    email.html = None;
    let (_, body) = capture_send(&email).await;
    assert_eq!(
        body["Content"]["Simple"]["Attachments"][1]["ContentDisposition"],
        "ATTACHMENT"
    );
}

/// AWS answers a bogus access key with `UnrecognizedClientException`, which
/// is the code the provider-test path already surfaced. Creating the
/// provider must refuse those credentials rather than storing them active.
#[tokio::test]
async fn unrecognized_client_exception_is_an_invalid_credential_rejection() {
    let (endpoint, server) =
        serve_one_aws_error("403 Forbidden", "UnrecognizedClientException").await;

    let result = verify_ses_credentials(
        &SesCredentials {
            access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
            secret_access_key: "invalid".to_string(),
            endpoint_url: Some(endpoint),
        },
        "eu-west-1",
    )
    .await;

    server.abort();

    match result {
        Err(EmailError::InvalidCredentials {
            ref provider_type,
            ref reason,
        }) => {
            assert_eq!(provider_type, "ses");
            assert!(
                reason.contains("UnrecognizedClientException"),
                "the rejection must name the AWS error code, got {reason:?}"
            );
        }
        other => {
            panic!("a key AWS does not recognise must be refused at save time, got {other:?}")
        }
    }
}

/// Adding a domain with credentials AWS rejects must name the cause. The
/// bug was `Display` on an `SdkError`, which prints the bare string
/// "service error" -- so the operator saw "Failed to create identity:
/// service error" with a 500 and no hint that the key was the problem.
#[tokio::test]
async fn create_identity_names_the_aws_code_for_rejected_credentials() {
    let (endpoint, server) =
        serve_one_aws_error("403 Forbidden", "UnrecognizedClientException").await;

    let provider = SesProvider::new(
        &SesCredentials {
            access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
            secret_access_key: "invalid".to_string(),
            endpoint_url: Some(endpoint),
        },
        "eu-west-1",
    )
    .await
    .expect("building the client must not require a reachable AWS");

    let result = provider.create_identity("mail.example.org").await;
    server.abort();

    match result {
        Err(EmailError::InvalidCredentials { ref reason, .. }) => {
            assert!(
                reason.contains("UnrecognizedClientException"),
                "the failure must name the AWS error code, got {reason:?}"
            );
            assert!(
                !reason.contains("service error"),
                "'service error' is the useless Display of SdkError, got {reason:?}"
            );
        }
        other => panic!("expected a typed credential rejection, got {other:?}"),
    }
}

/// A service error that is not about credentials still has to carry its AWS
/// code rather than collapsing to "service error".
#[tokio::test]
async fn create_identity_names_the_aws_code_for_other_service_errors() {
    let (endpoint, server) = serve_one_aws_error("400 Bad Request", "BadRequestException").await;

    let provider = SesProvider::new(
        &SesCredentials {
            access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
            secret_access_key: "secret".to_string(),
            endpoint_url: Some(endpoint),
        },
        "eu-west-1",
    )
    .await
    .expect("building the client must not require a reachable AWS");

    let result = provider.create_identity("mail.example.org").await;
    server.abort();

    match result {
        Err(EmailError::AwsSes(ref message)) => {
            assert!(
                message.contains("BadRequestException"),
                "the failure must name the AWS error code, got {message:?}"
            );
            assert!(
                message.contains("mail.example.org"),
                "the failure must name what it was doing, got {message:?}"
            );
        }
        other => panic!("expected a typed SES error, got {other:?}"),
    }
}

/// An SES endpoint that accepts the connection and never answers must not
/// hold a provider save open: the check gives up with a typed timeout that
/// names what it was doing.
#[tokio::test]
async fn credential_check_times_out_when_ses_never_answers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let port = listener.local_addr().expect("local addr").port();
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            // Keep every connection open without ever replying.
            held.push(stream);
        }
    });

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        verify_ses_credentials_within(
            &SesCredentials {
                access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
                secret_access_key: "secret".to_string(),
                endpoint_url: Some(format!("http://127.0.0.1:{port}")),
            },
            "eu-west-1",
            std::time::Duration::from_secs(1),
        ),
    )
    .await
    .expect("the credential check must return on its own, not hang until the guard fires");
    server.abort();

    match outcome {
        Err(EmailError::ProviderTimeout {
            ref provider,
            ref operation,
            timeout_secs,
        }) => {
            assert_eq!(provider, "ses");
            assert_eq!(timeout_secs, 1);
            assert!(
                operation.contains("eu-west-1"),
                "the timeout must name the region it waited on, got {operation:?}"
            );
        }
        other => panic!("expected a typed SES timeout, got {other:?}"),
    }
}

/// The production client carries an explicit operation deadline; the SDK
/// default bounds the connect only.
#[tokio::test]
async fn ses_clients_are_built_with_an_operation_deadline() {
    let config = load_ses_config(
        &SesCredentials {
            access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
            secret_access_key: "secret".to_string(),
            endpoint_url: Some("http://127.0.0.1:9".to_string()),
        },
        "eu-west-1",
        "temps-email-test",
        std::time::Duration::from_secs(SES_OPERATION_TIMEOUT_SECONDS),
    )
    .await;
    let timeouts = config
        .timeout_config()
        .expect("the SES config must carry a timeout configuration");
    assert_eq!(
        timeouts.operation_timeout(),
        Some(std::time::Duration::from_secs(
            SES_OPERATION_TIMEOUT_SECONDS
        ))
    );
}

/// A key that reaches AWS and is merely denied this one read-only call is
/// still a working key: narrowly-scoped send-only policies routinely omit
/// `ses:GetAccount`, so the provider must still be accepted.
#[tokio::test]
async fn access_denied_for_get_account_still_accepts_the_credentials() {
    let (endpoint, server) = serve_one_aws_error("403 Forbidden", "AccessDeniedException").await;

    let result = verify_ses_credentials(
        &SesCredentials {
            access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
            secret_access_key: "secret".to_string(),
            endpoint_url: Some(endpoint),
        },
        "eu-west-1",
    )
    .await;

    server.abort();

    assert!(
        result.is_ok(),
        "AccessDenied on ses:GetAccount must not reject a valid key, got {result:?}"
    );
}

#[test]
fn successful_response_without_message_id_is_delivery_unknown() {
    let result = require_ses_message_id(None);

    assert!(matches!(
        result,
        Err(EmailError::ProviderDeliveryUnknown(reason))
            if reason.contains("returned no message ID")
    ));
}

#[test]
fn ses_construction_failure_is_non_retryable_send_failed() {
    use aws_sdk_sesv2::error::SdkError;

    let error: SdkError<aws_sdk_sesv2::operation::send_email::SendEmailError> =
        SdkError::construction_failure(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "missing required field",
        ));
    let result = classify_ses_send_retryability(error);
    assert!(
        matches!(
            result,
            EmailError::SendFailed {
                retryable: false,
                ..
            }
        ),
        "ConstructionFailure must be non-retryable SendFailed, got: {result:?}"
    );
}

#[test]
fn ses_timeout_error_is_delivery_unknown() {
    use aws_sdk_sesv2::error::SdkError;

    let error: SdkError<aws_sdk_sesv2::operation::send_email::SendEmailError> =
        SdkError::timeout_error(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        ));
    let result = classify_ses_send_retryability(error);
    assert!(
        matches!(result, EmailError::ProviderDeliveryUnknown(_)),
        "TimeoutError must be ProviderDeliveryUnknown (ambiguous), got: {result:?}"
    );
}

#[test]
fn test_ses_credentials_serialization() {
    let creds = SesCredentials {
        access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
        endpoint_url: None,
    };

    let json = serde_json::to_string(&creds).unwrap();
    assert!(json.contains("access_key_id"));
    assert!(json.contains("secret_access_key"));
    // endpoint_url should not be serialized when None
    assert!(!json.contains("endpoint_url"));

    let deserialized: SesCredentials = serde_json::from_str(&json).unwrap();
    assert_eq!(deserialized.access_key_id, creds.access_key_id);
}

#[test]
fn test_ses_credentials_with_endpoint_serialization() {
    let creds = SesCredentials {
        access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
        endpoint_url: Some("http://localhost:4566".to_string()),
    };

    let json = serde_json::to_string(&creds).unwrap();
    assert!(json.contains("endpoint_url"));
    assert!(json.contains("http://localhost:4566"));

    let deserialized: SesCredentials = serde_json::from_str(&json).unwrap();
    assert_eq!(
        deserialized.endpoint_url,
        Some("http://localhost:4566".to_string())
    );
}

// ── ses_verification_status_to_status ────────────────────────────────────

#[test]
fn ses_verification_status_to_status_maps_success_to_verified() {
    assert!(matches!(
        ses_verification_status_to_status(Some(&aws_sdk_sesv2::types::VerificationStatus::Success)),
        VerificationStatus::Verified
    ));
}

#[test]
fn ses_verification_status_to_status_maps_failed_with_reason() {
    match ses_verification_status_to_status(Some(&aws_sdk_sesv2::types::VerificationStatus::Failed))
    {
        VerificationStatus::Failed(_) => {}
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[test]
fn ses_verification_status_to_status_defaults_missing_to_not_started() {
    assert!(matches!(
        ses_verification_status_to_status(None),
        VerificationStatus::NotStarted
    ));
}

/// The SDK may repeat a send only when the one before surely did not go out.
#[tokio::test]
async fn a_send_is_repeated_only_when_it_was_surely_not_made() {
    use aws_smithy_runtime_api::client::{
        interceptors::context::Input, orchestrator::OrchestratorError, result::ConnectorError,
    };
    use aws_smithy_runtime_api::http::{Response, StatusCode};
    let context = || InterceptorContext::new(Input::doesnt_matter());
    let allowed = RetryAction::NoActionIndicated;
    let forbidden = RetryAction::RetryForbidden;

    for (status, action) in [
        // A success the SDK could not read, for example because it was cut.
        (200, &forbidden),
        (400, &allowed),
        (429, &allowed),
        (500, &forbidden),
        (503, &forbidden),
    ] {
        let mut context = context();
        context.set_response(Response::new(
            StatusCode::try_from(status).unwrap(),
            "".into(),
        ));
        assert_eq!(&NeverSendTwice.classify_retry(&context), action, "{status}");
    }

    // Nobody listens on the port, so the connection never opens.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build_http::<String>();
    let unopened = client.get(url.parse().unwrap()).await.unwrap_err();
    for (error, action) in [
        (ConnectorError::io(unopened.into()), &allowed),
        (ConnectorError::io("connection cut".into()), &forbidden),
        (ConnectorError::timeout("too slow".into()), &forbidden),
    ] {
        let mut context = context();
        context.set_output_or_error(Err(OrchestratorError::connector(error)));
        assert_eq!(&NeverSendTwice.classify_retry(&context), action);
    }
}
