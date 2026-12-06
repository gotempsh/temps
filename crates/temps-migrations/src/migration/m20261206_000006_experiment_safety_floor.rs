// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Raise the lowest `min_exposed_per_variant` of experiment safety
//! settings from 10 to 100 (ADR-126 D7): an automatic stop on ten visitors
//! a side acts on noise. A project that saved less is raised to 100.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
UPDATE experiment_safety_settings SET min_exposed_per_variant = 100
    WHERE min_exposed_per_variant < 100;
ALTER TABLE experiment_safety_settings
    DROP CONSTRAINT IF EXISTS experiment_safety_settings_min_exposed_per_variant_check;
ALTER TABLE experiment_safety_settings
    ADD CONSTRAINT experiment_safety_settings_min_exposed_per_variant_check
    CHECK (min_exposed_per_variant >= 100);
"#;

pub(crate) const DOWN_SQL: &str = r#"
ALTER TABLE experiment_safety_settings
    DROP CONSTRAINT IF EXISTS experiment_safety_settings_min_exposed_per_variant_check;
ALTER TABLE experiment_safety_settings
    ADD CONSTRAINT experiment_safety_settings_min_exposed_per_variant_check
    CHECK (min_exposed_per_variant >= 10);
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    /// Restores the old floor; raised values stay at 100.
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN_SQL).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_below_the_new_floor_are_raised_before_the_check() {
        let raise = UP_SQL.find("UPDATE").unwrap();
        let check = UP_SQL.find("ADD CONSTRAINT").unwrap();
        assert!(raise < check);
        assert!(UP_SQL.contains(">= 100") && DOWN_SQL.contains(">= 10)"));
    }
}
