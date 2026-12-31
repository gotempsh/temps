// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asking whether a managed service may run the image somebody chose for it.
//!
//! The images Temps itself picks for an engine are not asked about, in any
//! version: a plugin must not stop someone from creating a database by
//! accident. A service that exists keeps its image: only a request that sets
//! or changes it is asked about.

use std::collections::HashMap;

use temps_core::{ImageRole, WorkloadSource, WorkloadSourceError};
use temps_docker_util::image_reference::ImageReference;

use crate::parameter_strategies;
use crate::services::{ExternalServiceError, ExternalServiceManager};

const IMAGE_PARAMETER: &str = "docker_image";

impl ExternalServiceManager {
    /// May a service of the type `strategy_key` names run `image`? Asked by
    /// every request that names one, before anything is stored.
    pub async fn check_service_image(
        &self,
        strategy_key: &str,
        image: &str,
    ) -> Result<(), ExternalServiceError> {
        Ok(self.ask_about_image(strategy_key, image).await?)
    }

    /// [`Self::check_service_image`] for a caller with errors of its own.
    pub(crate) async fn ask_about_image(
        &self,
        strategy_key: &str,
        image: &str,
    ) -> Result<(), WorkloadSourceError> {
        if !self.workload_sources.has_gate()
            || image.is_empty()
            || is_image_of_engine(strategy_key, image)
        {
            return Ok(());
        }
        self.workload_sources
            .check_for_server(&[WorkloadSource::Image {
                reference: image.to_string(),
                role: ImageRole::ManagedService {
                    service_type: strategy_key.to_string(),
                },
            }])
            .await
    }

    pub(super) async fn check_image_parameter(
        &self,
        strategy_key: &str,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<(), ExternalServiceError> {
        let image = parameters
            .get(IMAGE_PARAMETER)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        self.check_service_image(strategy_key, image).await
    }
}

/// Whether `image` is from the repository Temps takes this engine from.
fn is_image_of_engine(strategy_key: &str, image: &str) -> bool {
    let Some(strategy) = parameter_strategies::get_strategy(strategy_key) else {
        return false;
    };
    let mut defaults = HashMap::new();
    if strategy.auto_generate_missing(&mut defaults).is_err() {
        return false;
    }
    let repository = |image: &str| ImageReference::parse(image).ok().map(|image| image.name());
    let engine = defaults
        .get(IMAGE_PARAMETER)
        .and_then(serde_json::Value::as_str)
        .and_then(repository);
    engine.is_some() && engine == repository(image)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::{GateDecision, WorkloadSourceScope, WorkloadSources};

    use super::*;
    use crate::externalsvc::ServiceType;
    use crate::services::test_support::{
        control_plane_manager_with_db, unreachable_docker_manager,
    };
    use crate::services::CreateExternalServiceRequest;

    /// Everything that is asked about is refused, and named in the refusal.
    fn refuse_everything() -> WorkloadSources {
        WorkloadSources::gated_by(Arc::new(
            |_: WorkloadSourceScope, sources: &[WorkloadSource]| GateDecision::Block {
                reason: format!("{sources:?}"),
            },
        ))
    }

    fn manager_that_refuses() -> ExternalServiceManager {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        control_plane_manager_with_db(Arc::new(db)).with_workload_sources(refuse_everything())
    }

    #[tokio::test]
    async fn the_image_of_an_engine_is_not_asked_about_in_any_version() {
        let manager = manager_that_refuses();
        for engine in ["postgres", "redis", "mongodb", "mariadb", "rustfs"] {
            let mut defaults = HashMap::new();
            parameter_strategies::get_strategy(engine)
                .expect("a strategy")
                .auto_generate_missing(&mut defaults)
                .expect("defaults");
            manager
                .check_image_parameter(engine, &defaults)
                .await
                .unwrap_or_else(|error| panic!("{engine}: {error}"));
        }
        manager
            .check_service_image("postgres", "gotempsh/postgres-walg:17-bookworm")
            .await
            .expect("another version of the same image");
        manager
            .check_image_parameter("postgres", &HashMap::new())
            .await
            .expect("no image named");
    }

    /// A caller creating several resources at once hears it from the check
    /// it makes before the first.
    #[tokio::test]
    async fn a_request_is_checked_together_with_its_image() {
        let manager = unreachable_docker_manager().with_workload_sources(refuse_everything());
        let request = |parameters: serde_json::Value| CreateExternalServiceRequest {
            name: "shop-db".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::from_value(parameters).expect("an object"),
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
        };
        manager
            .validate_create_request(&request(serde_json::json!({})))
            .await
            .expect("the image of the engine");
        let outcome = manager
            .validate_create_request(&request(
                serde_json::json!({ "docker_image": "example.com/postgres:18" }),
            ))
            .await;
        assert!(
            matches!(outcome, Err(ExternalServiceError::SourceRefused(_))),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn an_image_somebody_chose_is_asked_about() {
        let manager = manager_that_refuses();
        for image in [
            "postgres:18",
            "evil.example.com/gotempsh/postgres-walg:18-bookworm",
            "gotempsh/postgres-walg-other:18",
            "gotempsh/redis-walg:8-bookworm",
        ] {
            let error = manager
                .check_service_image("postgres", image)
                .await
                .unwrap_err();
            let ExternalServiceError::SourceRefused(WorkloadSourceError::Refused { reason }) =
                &error
            else {
                panic!("{image}: {error}");
            };
            assert!(
                reason.contains(image) && reason.contains("postgres"),
                "{reason}"
            );
        }
    }

    /// An S3 service runs one of several engines. The image of the one it was
    /// asked to run is Temps' own; the image of another is not.
    #[tokio::test]
    async fn an_s3_service_is_asked_about_by_the_engine_it_runs() {
        let create = |image: String| async move {
            unreachable_docker_manager()
                .with_workload_sources(refuse_everything())
                .create_service(CreateExternalServiceRequest {
                    name: "example-assets".to_string(),
                    service_type: ServiceType::S3,
                    version: None,
                    parameters: HashMap::from([
                        ("backend".to_string(), serde_json::json!("garage")),
                        (IMAGE_PARAMETER.to_string(), serde_json::json!(image)),
                    ]),
                    node_id: None,
                    topology: "standalone".to_string(),
                    members: Vec::new(),
                })
                .await
                .map(|service| service.id)
        };
        let mut garage = HashMap::new();
        parameter_strategies::get_strategy("garage")
            .expect("a strategy")
            .auto_generate_missing(&mut garage)
            .expect("defaults");
        let default = garage[IMAGE_PARAMETER].as_str().expect("an image");
        let outcome = create(default.to_string()).await;
        // The database of this test knows nothing, so it stops later.
        assert!(
            outcome.is_err() && !matches!(outcome, Err(ExternalServiceError::SourceRefused(_))),
            "{outcome:?}"
        );
        let outcome = create("evil.example.com/garage:v1".to_string()).await;
        assert!(
            matches!(outcome, Err(ExternalServiceError::SourceRefused(_))),
            "{outcome:?}"
        );
    }
}
