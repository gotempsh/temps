// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Validation and merging of a service's container environment overrides
//! (the `env` parameter) on create and update. The policy itself lives in
//! [`crate::env_overrides`].

use crate::services::*;
use std::collections::HashMap;

impl ExternalServiceManager {
    /// The environment override policy of a service, or why it has none.
    /// PostgreSQL clusters are refused: their members are created by the
    /// cluster reconciler, which does not apply overrides.
    pub(super) fn env_override_policy(
        strategy_key: &str,
        topology: &str,
    ) -> Result<
        &'static crate::env_overrides::EnvOverridePolicy,
        crate::env_overrides::EnvOverrideError,
    > {
        if topology == "cluster" {
            return Err(crate::env_overrides::EnvOverrideError::NotSupported {
                service_type: format!("{strategy_key} cluster"),
                reason: crate::env_overrides::CLUSTER_REASON,
            });
        }
        crate::env_overrides::policy_for_strategy(strategy_key).ok_or_else(|| {
            crate::env_overrides::EnvOverrideError::NotSupported {
                service_type: strategy_key.to_string(),
                reason: crate::env_overrides::NO_POLICY_REASON,
            }
        })
    }

    /// Validate and canonicalise the `env` parameter of a create request
    /// against the policy of the engine `strategy_key` selects. A type with
    /// no policy refuses `env` rather than ignoring it.
    pub(super) fn normalize_env_overrides_for_creation(
        strategy_key: &str,
        topology: &str,
        parameters: &mut HashMap<String, serde_json::Value>,
    ) -> Result<(), ExternalServiceError> {
        let Some(value) = parameters.remove(crate::env_overrides::ENV_OVERRIDES_PARAMETER) else {
            return Ok(());
        };
        if value.is_null() {
            return Ok(());
        }
        let policy = Self::env_override_policy(strategy_key, topology).map_err(|e| {
            ExternalServiceError::ParameterValidationFailed {
                service_id: 0,
                reason: e.to_string(),
            }
        })?;
        let stored = crate::env_overrides::validate_for_creation(policy, &value).map_err(|e| {
            ExternalServiceError::ParameterValidationFailed {
                service_id: 0,
                reason: e.to_string(),
            }
        })?;
        if let Some(stored) = stored {
            parameters.insert(
                crate::env_overrides::ENV_OVERRIDES_PARAMETER.to_string(),
                stored,
            );
        }
        Ok(())
    }

    /// Merge an `env` update into the stored parameters of `service_id`.
    ///
    /// `strategy_key` is the update strategy, which configures a MinIO-backed
    /// S3 service like any S3 service; the override policy instead follows
    /// the engine that actually runs, read from the stored `backend`.
    /// `node_id` tells an imported service (on this server, with the
    /// operator's `container_name` stamped by import) from a managed service
    /// on a worker node, whose stored `container_name` is the one the agent
    /// reported for the container Temps created.
    pub(super) fn apply_env_overrides_update(
        service_id: i32,
        strategy_key: &str,
        topology: &str,
        node_id: Option<i32>,
        parameters: &mut HashMap<String, serde_json::Value>,
        update: &serde_json::Value,
    ) -> Result<(), ExternalServiceError> {
        let key = crate::env_overrides::ENV_OVERRIDES_PARAMETER;
        let invalid =
            |reason: String| ExternalServiceError::ParameterValidationFailed { service_id, reason };
        let on_minio = matches!(strategy_key, "s3" | "blob")
            && parameters
                .get("backend")
                .and_then(serde_json::Value::as_str)
                .and_then(|backend| crate::externalsvc::ManagedS3BackendKind::parse(backend).ok())
                == Some(crate::externalsvc::ManagedS3BackendKind::Minio);
        let strategy_key = if on_minio {
            crate::externalsvc::ManagedS3BackendKind::Minio.as_str()
        } else {
            strategy_key
        };
        let imported = node_id.is_none()
            && parameters
                .get("container_name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| !name.is_empty());
        let policy = if imported {
            Err(crate::env_overrides::EnvOverrideError::NotSupported {
                service_type: format!("imported {strategy_key}"),
                reason: crate::env_overrides::IMPORTED_REASON,
            })
        } else {
            Self::env_override_policy(strategy_key, topology)
        };
        let policy = match policy {
            Ok(policy) => policy,
            // Clearing what is not there is harmless; setting anything is not.
            Err(_) if update.is_null() && !parameters.contains_key(key) => return Ok(()),
            Err(error) => return Err(invalid(error.to_string())),
        };
        match crate::env_overrides::merge_update(policy, parameters.get(key), update)
            .map_err(|e| invalid(e.to_string()))?
        {
            Some(merged) => {
                parameters.insert(key.to_string(), merged);
            }
            None => {
                parameters.remove(key);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::externalsvc::ServiceType;
    use crate::services::test_support::*;

    /// A remote RustFS container gets the stored overrides; the agent's
    /// parameters arrive flattened, so `env` is a JSON string like `resources`.
    #[test]
    fn remote_rustfs_creation_passes_environment_overrides() {
        let manager = mock_service_manager(vec![]);
        let parameters = HashMap::from([
            ("access_key".to_string(), "AK".to_string()),
            ("secret_key".to_string(), "SK".to_string()),
            (
                "env".to_string(),
                r#"{"RUSTFS_OBS_USE_STDOUT":"false"}"#.to_string(),
            ),
        ]);
        let params = manager
            .build_remote_create_params(7, "assets", &ServiceType::S3, &parameters)
            .expect("remote params");
        assert_eq!(
            params
                .environment
                .get("RUSTFS_OBS_USE_STDOUT")
                .map(String::as_str),
            Some("false")
        );
        assert_eq!(
            params
                .environment
                .get("RUSTFS_ACCESS_KEY")
                .map(String::as_str),
            Some("AK")
        );
    }

    #[test]
    fn remote_postgres_creation_passes_environment_overrides() {
        let manager = mock_service_manager(vec![]);
        let parameters = HashMap::from([
            ("username".to_string(), "app".to_string()),
            ("password".to_string(), "pw".to_string()),
            ("database".to_string(), "app".to_string()),
            ("env".to_string(), r#"{"TZ":"Europe/Madrid"}"#.to_string()),
        ]);
        let params = manager
            .build_remote_create_params(7, "orders", &ServiceType::Postgres, &parameters)
            .expect("remote params");
        assert_eq!(
            params.environment.get("TZ").map(String::as_str),
            Some("Europe/Madrid")
        );
        assert_eq!(
            params.environment.get("POSTGRES_USER").map(String::as_str),
            Some("app")
        );
    }

    #[test]
    fn env_on_create_is_validated_and_canonicalised_for_rustfs_types() {
        for key in ["s3", "rustfs", "blob"] {
            let mut parameters = HashMap::from([(
                "env".to_string(),
                serde_json::json!({ "RUSTFS_OBS_USE_STDOUT": false }),
            )]);
            ExternalServiceManager::normalize_env_overrides_for_creation(
                key,
                "standalone",
                &mut parameters,
            )
            .unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(
                parameters["env"],
                serde_json::json!({ "RUSTFS_OBS_USE_STDOUT": "false" }),
                "{key}"
            );
        }
    }

    /// Every engine takes overrides a variable Temps does not manage.
    #[test]
    fn env_on_create_is_accepted_for_every_managed_engine() {
        for key in ["postgres", "redis", "kv", "mariadb", "mongodb", "garage"] {
            let mut parameters = HashMap::from([(
                "env".to_string(),
                serde_json::json!({ "MALLOC_ARENA_MAX": 2 }),
            )]);
            ExternalServiceManager::normalize_env_overrides_for_creation(
                key,
                "standalone",
                &mut parameters,
            )
            .unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(
                parameters["env"],
                serde_json::json!({ "MALLOC_ARENA_MAX": "2" }),
                "{key}"
            );
        }
    }

    /// Legacy MinIO and PostgreSQL clusters refuse `env` instead of silently
    /// dropping it.
    #[test]
    fn env_on_create_is_refused_for_minio_and_postgres_clusters() {
        for (key, topology, expected) in [
            ("minio", "standalone", "not supported for minio services"),
            (
                "postgres",
                "cluster",
                "not supported for postgres cluster services",
            ),
        ] {
            let mut parameters =
                HashMap::from([("env".to_string(), serde_json::json!({ "ANYTHING": "1" }))]);
            match ExternalServiceManager::normalize_env_overrides_for_creation(
                key,
                topology,
                &mut parameters,
            ) {
                Err(ExternalServiceError::ParameterValidationFailed { reason, .. }) => {
                    assert!(reason.contains(expected), "{reason}");
                }
                other => panic!("{key}: expected a validation error, got {other:?}"),
            }
        }
    }

    #[test]
    fn env_on_create_refuses_a_denylisted_key_with_a_clear_error() {
        let mut parameters = HashMap::from([(
            "env".to_string(),
            serde_json::json!({ "RUSTFS_SECRET_KEY": "attacker" }),
        )]);
        match ExternalServiceManager::normalize_env_overrides_for_creation(
            "s3",
            "standalone",
            &mut parameters,
        ) {
            Err(ExternalServiceError::ParameterValidationFailed { reason, .. }) => {
                assert!(
                    reason.contains("RUSTFS_SECRET_KEY") && reason.contains("managed by Temps"),
                    "{reason}"
                );
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
    }

    #[test]
    fn env_update_merges_into_stored_parameters_and_clears() {
        let mut parameters = HashMap::from([
            ("port".to_string(), serde_json::json!("9002")),
            (
                "env".to_string(),
                serde_json::json!({
                    "RUSTFS_OBS_ENDPOINT_HEADERS": "Authorization=Bearer%20real",
                    "RUSTFS_OBS_SAMPLE_RATIO": "0.5",
                }),
            ),
        ]);
        ExternalServiceManager::apply_env_overrides_update(
            7,
            "rustfs",
            "standalone",
            None,
            &mut parameters,
            &serde_json::json!({
                "RUSTFS_OBS_ENDPOINT_HEADERS": "***",
                "RUSTFS_OBS_USE_STDOUT": "false",
                "RUSTFS_OBS_SAMPLE_RATIO": null,
            }),
        )
        .expect("valid update");
        assert_eq!(
            parameters["env"],
            serde_json::json!({
                "RUSTFS_OBS_ENDPOINT_HEADERS": "Authorization=Bearer%20real",
                "RUSTFS_OBS_USE_STDOUT": "false",
            })
        );
        assert_eq!(parameters["port"], serde_json::json!("9002"));

        ExternalServiceManager::apply_env_overrides_update(
            7,
            "rustfs",
            "standalone",
            None,
            &mut parameters,
            &serde_json::Value::Null,
        )
        .expect("clear");
        assert!(!parameters.contains_key("env"));
    }

    #[test]
    fn env_update_errors_name_the_service() {
        let mut parameters = HashMap::new();
        match ExternalServiceManager::apply_env_overrides_update(
            42,
            "s3",
            "standalone",
            None,
            &mut parameters,
            &serde_json::json!({ "RUSTFS_ADDRESS": ":9000" }),
        ) {
            Err(ExternalServiceError::ParameterValidationFailed { service_id, reason }) => {
                assert_eq!(service_id, 42);
                assert!(reason.contains("RUSTFS_ADDRESS"), "{reason}");
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
        assert!(matches!(
            ExternalServiceManager::apply_env_overrides_update(
                42,
                "postgres",
                "standalone",
                None,
                &mut parameters,
                &serde_json::json!({ "PGDATA": "/x" }),
            ),
            Err(ExternalServiceError::ParameterValidationFailed { service_id: 42, .. })
        ));
        assert!(matches!(
            ExternalServiceManager::apply_env_overrides_update(
                42,
                "postgres",
                "cluster",
                None,
                &mut parameters,
                &serde_json::json!({ "TZ": "UTC" }),
            ),
            Err(ExternalServiceError::ParameterValidationFailed { service_id: 42, .. })
        ));
        // An imported service runs a container Temps never recreates.
        let mut imported = HashMap::from([(
            "container_name".to_string(),
            serde_json::json!("existing-db"),
        )]);
        match ExternalServiceManager::apply_env_overrides_update(
            42,
            "postgres",
            "standalone",
            None,
            &mut imported,
            &serde_json::json!({ "TZ": "UTC" }),
        ) {
            Err(ExternalServiceError::ParameterValidationFailed { reason, .. }) => {
                assert!(reason.contains("imported postgres"), "{reason}");
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
        // A managed service on a worker node also stores the container name
        // the agent reported; it is not imported and takes overrides.
        let mut on_worker = HashMap::from([(
            "container_name".to_string(),
            serde_json::json!("postgres-orders"),
        )]);
        ExternalServiceManager::apply_env_overrides_update(
            42,
            "postgres",
            "standalone",
            Some(3),
            &mut on_worker,
            &serde_json::json!({ "TZ": "UTC" }),
        )
        .expect("a worker service accepts overrides");
        assert_eq!(on_worker["env"], serde_json::json!({ "TZ": "UTC" }));
        // Clearing nothing on a service without a policy is not an error.
        assert!(ExternalServiceManager::apply_env_overrides_update(
            42,
            "minio",
            "standalone",
            None,
            &mut parameters,
            &serde_json::Value::Null,
        )
        .is_ok());

        // An S3 service on MinIO is updated with the s3 strategy, but MinIO
        // takes no overrides: the stored backend decides the policy.
        let mut on_minio = HashMap::from([("backend".to_string(), serde_json::json!("minio"))]);
        match ExternalServiceManager::apply_env_overrides_update(
            42,
            "s3",
            "standalone",
            None,
            &mut on_minio,
            &serde_json::json!({ "TZ": "UTC" }),
        ) {
            Err(ExternalServiceError::ParameterValidationFailed { reason, .. }) => {
                assert!(reason.contains("minio"), "{reason}");
            }
            other => panic!("expected the MinIO refusal, got {other:?}"),
        }
        assert!(!on_minio.contains_key("env"));
    }

    /// Secret-like override values are write-only in detail responses.
    #[test]
    fn detail_masking_hides_secret_env_values() {
        let mut parameters = HashMap::from([(
            "env".to_string(),
            serde_json::json!({
                "RUSTFS_OBS_ENDPOINT": "http://otel:4318",
                "RUSTFS_OBS_ENDPOINT_HEADERS": "Authorization=Bearer%20real",
            }),
        )]);
        ExternalServiceManager::mask_sensitive_parameter_values(&mut parameters);
        assert_eq!(
            parameters["env"],
            serde_json::json!({
                "RUSTFS_OBS_ENDPOINT": "http://otel:4318",
                "RUSTFS_OBS_ENDPOINT_HEADERS": "***",
            })
        );
    }
}
