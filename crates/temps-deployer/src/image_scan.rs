// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Wire contract for scanning an image on the node that built it.
//!
//! A worker build leaves its image on the worker. Scanning it there, instead
//! of copying it to the control plane first, keeps the multi-minute scan off
//! the control plane and lets a control plane with no Docker daemon scan at
//! all. The control plane persists the findings exactly as it persists those
//! of a local scan; the node only runs the scanner.
//!
//! The scanner's own types live in `temps-vulnerability-scanner`, which
//! depends on this crate, so the contract is restated here as plain data.

use serde::{Deserialize, Serialize};

/// How long the agent lets a scan wait for an image-operation slot. Builds
/// hold the same slot for up to their own 30-minute deadline.
pub const SCAN_ADMISSION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// How long a scan may run once it holds a slot.
pub const SCAN_RUN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// What the control plane waits for a scan answer: the agent's two
/// deadlines in sequence, plus a minute of transfer and serialization. A
/// client that gave up earlier would discard a scan the agent was still
/// entitled to finish.
pub const SCAN_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(
    SCAN_ADMISSION_DEADLINE.as_secs() + SCAN_RUN_DEADLINE.as_secs() + 60,
);

/// Most findings one report may carry. A report over the limit is refused by
/// the agent rather than truncated: a partial list would read as a clean
/// bill of health for whatever fell off the end.
pub const MAX_SCAN_FINDINGS: usize = 50_000;

/// Largest report body the control plane reads from a node.
pub const MAX_SCAN_REPORT_BYTES: usize = 32 * 1024 * 1024;

/// `POST /agent/images/scan` body.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ImageScanRequest {
    /// Image reference on the node, e.g. `temps-app:3f2a`.
    pub image: String,
    /// Image id the control plane recorded at build time. When present, the
    /// node refuses to scan a tag that now names a different image, so the
    /// findings always describe the image that was deployed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_image_id: Option<String>,
    /// The caller can record a scan made with a database the node could not
    /// refresh (`database_refresh_error` in the report). A control plane that
    /// predates that field does not send this one, and would store such a
    /// scan as an ordinary one, "no findings" reading as a clean image. The
    /// node therefore fails that scan for a caller that does not say so, as
    /// it did before it could scan with an older database at all.
    #[serde(default)]
    pub accepts_stale_database: bool,
}

/// One vulnerability found in an image.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ImageScanFinding {
    pub vulnerability_id: String,
    pub package_name: String,
    pub installed_version: String,
    #[serde(default)]
    pub fixed_version: Option<String>,
    /// `CRITICAL`, `HIGH`, `MEDIUM`, `LOW`; anything else is `UNKNOWN`.
    pub severity: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
    #[serde(default)]
    pub cvss_score: Option<f32>,
    #[serde(default)]
    pub primary_url: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub published_date: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_modified_date: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub vuln_type: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
}

/// The result of a scan run on a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ImageScanReport {
    /// Id of the image that was scanned, as the node's daemon reports it.
    pub image_id: String,
    pub scanner: String,
    #[serde(default)]
    pub scanner_version: Option<String>,
    /// When the vulnerability database the scan used was published. Absent
    /// when the node could not tell, or runs an agent that does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub database_updated_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Why the node could not refresh its vulnerability database, when it
    /// scanned with the one it already had: the findings are then those of an
    /// older database, and an empty list is not a clean result. Absent when
    /// the database was refreshed, or from an agent that does not report it.
    ///
    /// Independent of `database_updated_at`: the date can be unknown for a
    /// scan that is known to have used an old database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_refresh_error: Option<String>,
    /// Which database `database_refresh_error` is about: `vulnerability`, the
    /// advisories dated by `database_updated_at`, or `java`, the index of Java
    /// libraries dated by `java_database_updated_at`. Absent with no refresh
    /// error; a name the reader does not know leaves the database unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_database: Option<String>,
    /// When the index of Java libraries the scan used was published. Sent
    /// when that index is the database that could not be refreshed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub java_database_updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub findings: Vec<ImageScanFinding>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The client must outwait the agent: a scan admitted at the end of the
    /// admission window still gets its full run time before the request ends.
    #[test]
    fn request_timeout_covers_admission_plus_the_run() {
        assert!(SCAN_REQUEST_TIMEOUT > SCAN_ADMISSION_DEADLINE + SCAN_RUN_DEADLINE);
    }

    fn report() -> ImageScanReport {
        ImageScanReport {
            image_id: "sha256:built".to_string(),
            scanner: "trivy".to_string(),
            scanner_version: None,
            database_updated_at: None,
            database_refresh_error: None,
            stale_database: None,
            java_database_updated_at: None,
            findings: Vec::new(),
        }
    }

    /// A report from an agent older than these fields has neither: what the
    /// database was is then unknown, not an error.
    #[test]
    fn a_report_without_the_database_fields_is_still_read() {
        let report: ImageScanReport = serde_json::from_str(
            r#"{"image_id":"sha256:built","scanner":"trivy","scanner_version":null,"findings":[]}"#,
        )
        .expect("an older agent's report");
        assert_eq!(report.database_updated_at, None);
        assert_eq!(report.database_refresh_error, None);
        assert_eq!(report.stale_database, None);
        assert_eq!(report.java_database_updated_at, None);
    }

    /// What is not known is left out, so a report that fitted the size limit
    /// before these fields existed still fits, and a control plane older than
    /// them reads the same body it always did.
    #[test]
    fn unknown_database_fields_are_not_sent() {
        let body = serde_json::to_value(report()).expect("a report");
        let mut sent: Vec<&str> = body
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        sent.sort_unstable();
        assert_eq!(
            sent,
            ["findings", "image_id", "scanner", "scanner_version"],
            "{body}"
        );
    }

    #[test]
    fn the_database_fields_survive_the_wire() {
        let sent = ImageScanReport {
            database_updated_at: chrono::DateTime::from_timestamp(1_766_000_000, 0),
            database_refresh_error: Some("failed to download Java DB".to_string()),
            stale_database: Some("java".to_string()),
            java_database_updated_at: chrono::DateTime::from_timestamp(1_759_000_000, 0),
            ..report()
        };
        let body = serde_json::to_string(&sent).expect("a report");
        let read: ImageScanReport = serde_json::from_str(&body).expect("the same report");
        assert_eq!(read, sent);
    }

    /// A control plane older than `accepts_stale_database` sends a request
    /// without it. The node must read that as "cannot record such a scan".
    #[test]
    fn a_request_from_an_older_control_plane_does_not_accept_a_stale_database() {
        let request: ImageScanRequest = serde_json::from_str(
            r#"{"image":"temps-app:3f2a","expected_image_id":"sha256:built"}"#,
        )
        .expect("an older control plane's request");
        assert!(!request.accepts_stale_database);
    }

    /// A node older than the field must still read the request of a control
    /// plane that sends it: this is the request as such a node declares it.
    #[test]
    fn an_older_node_reads_a_request_that_accepts_a_stale_database() {
        #[derive(Deserialize)]
        struct RequestBeforeTheField {
            image: String,
            #[serde(default)]
            expected_image_id: Option<String>,
        }
        let body = serde_json::to_string(&ImageScanRequest {
            image: "temps-app:3f2a".to_string(),
            expected_image_id: None,
            accepts_stale_database: true,
        })
        .expect("a request");
        assert!(body.contains(r#""accepts_stale_database":true"#), "{body}");
        let read: RequestBeforeTheField = serde_json::from_str(&body).expect("still a request");
        assert_eq!(read.image, "temps-app:3f2a");
        assert_eq!(read.expected_image_id, None);
    }
}
