// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Check, while an import is planned, the environment variable names the
//! import will give the new project.
//!
//! Project creation refuses a name a container cannot use and a name given
//! twice. An importer copies names from the source as they are, and the
//! execution creates services (a managed database, for example) before the
//! project, so a name refused only there would fail the import after those
//! were created. Checking the plan makes the import refuse before anything is
//! created, dry runs included, and says which names to fix.

use std::collections::HashSet;

use temps_import_types::{ImportPlan, ValidationLevel, ValidationResult};

const RULE_ID: &str = "import.env_vars.keys";
const RULE_NAME: &str = "Environment variable names";

/// The result of checking every name the import copies into the project: the
/// values not marked secret, and the secret ones too when the importer copies
/// secret values (`copies_secret_values`, as Coolify and Dokploy do). An
/// importer that leaves secret values behind never passes those names to
/// project creation; they are set again by hand.
pub(crate) fn check_env_var_keys(
    plan: &ImportPlan,
    copies_secret_values: bool,
) -> ValidationResult {
    let mut problems = Vec::new();
    let mut affected = Vec::new();
    let mut seen = HashSet::new();
    for variable in plan
        .deployment
        .env_vars
        .iter()
        .filter(|v| copies_secret_values || !v.is_secret)
    {
        match temps_core::names::env_var_key("key", &variable.key) {
            Ok(key) => {
                if !seen.insert(key.clone()) {
                    problems.push(format!("'{key}' is given more than once"));
                    affected.push(format!("deployment.env_vars.{key}"));
                }
            }
            Err(error) => {
                problems.push(error.to_string());
                affected.push("deployment.env_vars".to_string());
            }
        }
    }

    if problems.is_empty() {
        return ValidationResult {
            rule_id: RULE_ID.to_string(),
            rule_name: RULE_NAME.to_string(),
            level: ValidationLevel::Critical,
            passed: true,
            message: "Every environment variable name can be given to the project".to_string(),
            remediation: None,
            affected_resources: vec![],
        };
    }

    affected.dedup();
    ValidationResult {
        rule_id: RULE_ID.to_string(),
        rule_name: RULE_NAME.to_string(),
        level: ValidationLevel::Critical,
        passed: false,
        message: format!(
            "{} environment variable name(s) cannot be given to the new project: {}",
            problems.len(),
            problems.join("; ")
        ),
        remediation: Some(
            "Rename or remove these variables in the source (names use A-Z, a-z, 0-9, _, . \
             and -, and do not start with a digit), then plan the import again"
                .to_string(),
        ),
        affected_resources: affected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_import_types::plan::EnvironmentVariable;
    use temps_import_types::ValidationReport;

    /// The check as run for an importer that copies secret values.
    fn check_env_var_keys_copying(plan: &ImportPlan) -> ValidationResult {
        check_env_var_keys(plan, true)
    }

    fn plan_with(vars: &[(&str, bool)]) -> ImportPlan {
        let mut plan = super::super::tests::create_test_plan();
        plan.deployment.env_vars = vars
            .iter()
            .map(|(key, is_secret)| EnvironmentVariable {
                key: key.to_string(),
                value: "v".to_string(),
                is_secret: *is_secret,
                source_description: None,
            })
            .collect();
        plan
    }

    #[test]
    fn dotted_names_that_images_document_pass() {
        let result = check_env_var_keys_copying(&plan_with(&[
            ("discovery.type", false),
            ("app.mode", false),
            ("NODE_ENV", false),
        ]));
        assert!(result.passed, "{}", result.message);
    }

    #[test]
    fn a_name_project_creation_refuses_fails_the_plan() {
        let result = check_env_var_keys_copying(&plan_with(&[("NODE_ENV", false), ("A B", false)]));
        assert!(!result.passed);
        assert_eq!(result.level, ValidationLevel::Critical);
        assert!(result.message.contains("\"A B\""), "{}", result.message);

        let mut report = ValidationReport::new();
        report.add_result(result);
        assert!(!report.can_proceed());
    }

    #[test]
    fn a_name_given_twice_after_trimming_fails_the_plan() {
        let result = check_env_var_keys_copying(&plan_with(&[("FOO", false), (" FOO ", false)]));
        assert!(!result.passed);
        assert!(
            result.message.contains("'FOO' is given more than once"),
            "{}",
            result.message
        );
    }

    #[test]
    fn a_secret_name_is_checked_when_its_value_is_copied() {
        // Coolify and Dokploy copy secret values into the project, so a name
        // project creation refuses must stop the import before services exist.
        let result = check_env_var_keys(&plan_with(&[("API TOKEN", true)]), true);
        assert!(!result.passed);
        assert!(
            result.message.contains("\"API TOKEN\""),
            "{}",
            result.message
        );
        let twice = check_env_var_keys(&plan_with(&[("TOKEN", false), (" TOKEN", true)]), true);
        assert!(!twice.passed, "{}", twice.message);
    }

    #[test]
    fn a_secret_name_is_not_checked_when_its_value_is_left_behind() {
        let result = check_env_var_keys(&plan_with(&[("A B", true)]), false);
        assert!(result.passed, "{}", result.message);
    }
}
