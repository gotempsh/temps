// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The environment a service's backup and restore tools read S3 from.

use std::collections::HashMap;

use crate::{ServiceBackupRequest, ServiceRestoreRequest};

/// Build S3 environment variables for backup commands (WAL-G, etc.)
pub(super) fn build_s3_env(request: &ServiceBackupRequest) -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert(
        "AWS_ACCESS_KEY_ID".to_string(),
        request.s3.access_key_id.clone(),
    );
    env.insert(
        "AWS_SECRET_ACCESS_KEY".to_string(),
        request.s3.secret_key.clone(),
    );
    env.insert("AWS_REGION".to_string(), request.s3.region.clone());
    env.insert(
        "WALG_S3_PREFIX".to_string(),
        format!("s3://{}/{}", request.s3.bucket_name, request.s3_path),
    );
    if let Some(ref endpoint) = request.s3.endpoint {
        env.insert(
            "AWS_ENDPOINT".to_string(),
            temps_core::s3_endpoint::endpoint_url(endpoint),
        );
    }
    if request.s3.force_path_style
        || request
            .s3
            .endpoint
            .as_deref()
            .is_some_and(temps_core::s3_endpoint::endpoint_host_is_ip_literal)
    {
        env.insert("AWS_S3_FORCE_PATH_STYLE".to_string(), "true".to_string());
    }
    env
}

/// Build S3 environment variables for restore commands.
pub(super) fn build_s3_restore_env(request: &ServiceRestoreRequest) -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert(
        "AWS_ACCESS_KEY_ID".to_string(),
        request.s3.access_key_id.clone(),
    );
    env.insert(
        "AWS_SECRET_ACCESS_KEY".to_string(),
        request.s3.secret_key.clone(),
    );
    env.insert("AWS_REGION".to_string(), request.s3.region.clone());
    env.insert("WALG_S3_PREFIX".to_string(), request.s3_location.clone());
    if let Some(ref endpoint) = request.s3.endpoint {
        env.insert(
            "AWS_ENDPOINT".to_string(),
            temps_core::s3_endpoint::endpoint_url(endpoint),
        );
    }
    if request.s3.force_path_style
        || request
            .s3
            .endpoint
            .as_deref()
            .is_some_and(temps_core::s3_endpoint::endpoint_host_is_ip_literal)
    {
        env.insert("AWS_S3_FORCE_PATH_STYLE".to_string(), "true".to_string());
    }
    env
}
