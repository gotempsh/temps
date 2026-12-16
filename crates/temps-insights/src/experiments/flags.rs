// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The flag changes an experiment makes, behind a trait so a test can make
//! one of them fail part way through a stop.

use async_trait::async_trait;
use temps_flags::services::flag_service::{
    FlagWithEnvironments, SetEnvironmentValue, SetRules, UpdateFlag,
};
use temps_flags::{FlagError, FlagService};

#[async_trait]
pub trait ExperimentFlags: Send + Sync {
    async fn get(&self, project_id: i32, key: &str) -> Result<FlagWithEnvironments, FlagError>;

    async fn update(
        &self,
        project_id: i32,
        key: &str,
        request: UpdateFlag,
    ) -> Result<(), FlagError>;

    async fn set_rules(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: SetRules,
    ) -> Result<(), FlagError>;

    async fn set_environment_value(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: SetEnvironmentValue,
    ) -> Result<(), FlagError>;
}

#[async_trait]
impl ExperimentFlags for FlagService {
    async fn get(&self, project_id: i32, key: &str) -> Result<FlagWithEnvironments, FlagError> {
        FlagService::get(self, project_id, key).await
    }

    async fn update(
        &self,
        project_id: i32,
        key: &str,
        request: UpdateFlag,
    ) -> Result<(), FlagError> {
        FlagService::update(self, project_id, key, request)
            .await
            .map(|_| ())
    }

    async fn set_rules(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: SetRules,
    ) -> Result<(), FlagError> {
        FlagService::set_rules(self, project_id, key, environment_id, request)
            .await
            .map(|_| ())
    }

    async fn set_environment_value(
        &self,
        project_id: i32,
        key: &str,
        environment_id: i32,
        request: SetEnvironmentValue,
    ) -> Result<(), FlagError> {
        FlagService::set_environment_value(self, project_id, key, environment_id, request)
            .await
            .map(|_| ())
    }
}
