// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The names of the databases an instantiation creates.

use super::{
    managed_service_type, DatabaseChoice, InstantiationEngine, InstantiationError,
    InstantiationPlan,
};

/// The name of a database that is created for `owner`, the slug of a project
/// or template, unless the caller chose one.
pub(super) fn new_database_name(chosen: Option<&str>, database_type: &str, owner: &str) -> String {
    chosen.map_or_else(|| format!("{owner}-{database_type}"), str::to_string)
}

impl InstantiationEngine {
    /// Is the name of every database `plan` creates free, and the container
    /// name with it, and is it the name of one database only? Asked at the same
    /// time as [`Self::check_sources`]: a run that finds out later leaves the
    /// project it created behind.
    pub async fn check_database_names(
        &self,
        plan: &InstantiationPlan,
    ) -> Result<(), InstantiationError> {
        let group_slug = self.group_slug(plan).await?;
        let owner = group_slug.as_deref().unwrap_or(&plan.template.slug);
        let mut planned: Vec<(String, &str)> = Vec::new();
        for database in &plan.databases {
            let DatabaseChoice::Create { name } = &database.choice else {
                continue;
            };
            let service_type = managed_service_type(&database.database_type)?;
            let name = new_database_name(name.as_deref(), &database.database_type, owner);
            // Types of one kind share a choice, and with it the database.
            if let Some((_, other)) = planned.iter().find(|(planned, of)| {
                *planned == name
                    && !temps_presets::templates::managed_service_types_compatible(
                        of,
                        &database.database_type,
                    )
            }) {
                return Err(InstantiationError::Validation {
                    message: format!(
                        "The {other} and the {} database would both be named '{name}'; choose \
                         another name for one of them",
                        database.database_type
                    ),
                });
            }
            planned.push((name.clone(), &database.database_type));
            // The step that creates it does not say more about a taken name.
            self.external_services
                .check_new_service_name(service_type, &name)
                .await
                .map_err(|error| match error {
                    temps_providers::ExternalServiceError::ServiceNameConflict { name, .. } => {
                        InstantiationError::DatabaseNameTaken { name }
                    }
                    temps_providers::ExternalServiceError::ServiceNameRestoreConflict {
                        name,
                        ..
                    } => InstantiationError::DatabaseBeingRestored { name },
                    error => error.into(),
                })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
