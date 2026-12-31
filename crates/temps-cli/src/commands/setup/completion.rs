// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What `temps setup` reports once provisioning is done.

use super::*;

/// JSON output structure for automation
#[derive(serde::Serialize)]
struct SetupResult {
    success: bool,
    admin_email: String,
    admin_password: Option<String>,
    wildcard_domain: String,
    message: String,
}

/// What a finished provisioning has to report.
pub(super) struct Completion {
    pub(super) user: users::Model,
    pub(super) password: String,
    pub(super) wildcard_domain: String,
    pub(super) non_interactive: bool,
    pub(super) password_was_provided: bool,
    pub(super) output_format: OutputFormat,
}

impl Completion {
    /// `failure` is a later step that did not do what the operator asked for.
    pub(super) fn report(&self, failure: Option<&anyhow::Error>) -> anyhow::Result<()> {
        finish_setup(
            &self.user,
            &self.password,
            &self.wildcard_domain,
            self.non_interactive,
            self.password_was_provided,
            &self.output_format,
            failure,
        )
    }
}

fn setup_result(
    admin_email: &str,
    password: &str,
    wildcard_domain: &str,
    failure: Option<&anyhow::Error>,
) -> SetupResult {
    SetupResult {
        success: failure.is_none(),
        admin_email: admin_email.to_string(),
        admin_password: (!password.is_empty()).then(|| password.to_string()),
        wildcard_domain: wildcard_domain.to_string(),
        message: failure.map_or_else(
            || "Setup completed successfully".to_string(),
            |error| error.to_string(),
        ),
    }
}

/// How the text output closes: its title, and one line on the outcome.
fn closing(failure: Option<&anyhow::Error>) -> (&'static str, String) {
    match failure {
        None => ("Setup Complete!", "🎉 Temps is ready to use!".to_string()),
        Some(error) => ("Setup Not Finished", format!("⚠ {error}")),
    }
}

fn finish_setup(
    user: &users::Model,
    password: &str,
    wildcard_domain: &str,
    non_interactive: bool,
    password_was_provided: bool,
    output_format: &OutputFormat,
    failure: Option<&anyhow::Error>,
) -> anyhow::Result<()> {
    // JSON output for automation
    if matches!(output_format, OutputFormat::Json) {
        let result = setup_result(&user.email, password, wildcard_domain, failure);
        println!(
            "{}",
            serde_json::to_string_pretty(&result)
                .unwrap_or_else(|_| format!(r#"{{"success":{}}}"#, failure.is_none()))
        );
        return Ok(());
    }

    // Text output (default)
    let (title, headline) = closing(failure);
    print_section(title);

    let rule = "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━";
    let rule = if failure.is_some() {
        rule.bright_yellow()
    } else {
        rule.bright_green()
    };
    println!();
    println!("{rule}");
    println!("   {}", headline.bright_white().bold());
    println!("{rule}");
    println!();

    println!(
        "{} {}",
        "Wildcard Domain:".bright_white().bold(),
        wildcard_domain.bright_cyan()
    );

    // Only show password and prompt if password was auto-generated (not user-provided)
    // and we're not in non-interactive mode
    let show_password_prompt = !password.is_empty() && !password_was_provided;

    if show_password_prompt {
        println!(
            "{} {}",
            "Admin Email:".bright_white().bold(),
            user.email.bright_cyan()
        );
        println!(
            "{} {}",
            "Admin Password:".bright_white().bold(),
            password.bright_yellow().bold()
        );
        println!();
        println!(
            "{}",
            "⚠️  IMPORTANT: Save this password now!"
                .bright_yellow()
                .bold()
        );
        println!(
            "{}",
            "This is the only time it will be displayed.".bright_white()
        );
        println!();

        if !non_interactive {
            loop {
                if ask_confirmation("Have you saved the password? (y/n):")? {
                    break;
                }
                println!();
                println!(
                    "{} {}",
                    "Password:".bright_white().bold(),
                    password.bright_yellow().bold()
                );
                println!();
            }
        }
    } else if !password.is_empty() {
        // Password was provided by user, just show email
        println!(
            "{} {}",
            "Admin Email:".bright_white().bold(),
            user.email.bright_cyan()
        );
    }

    println!();
    println!("{}", "Next steps:".bright_white().bold());
    println!();
    println!("   {} Start the server:", "1.".bright_cyan());
    println!(
        "      {} TEMPS_DATABASE_URL=<URL> temps serve",
        "$".bright_cyan()
    );
    println!();
    println!(
        "   {} Access the admin panel at http://localhost:3000",
        "2.".bright_cyan()
    );
    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
    );
    println!();

    match failure {
        None => debug!("Setup completed successfully"),
        Some(error) => debug!("Setup did not finish: {error}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Automation reads the generated password from here, and must not read a
    /// success when the console list it asked for was not stored.
    #[test]
    fn the_json_result_reports_a_failed_step_and_keeps_the_password() {
        let failure = anyhow::anyhow!("the console allowlist was not saved");
        let result = setup_result(
            "admin@example.com",
            "generated",
            "*.example.com",
            Some(&failure),
        );
        assert!(!result.success);
        assert!(result.message.contains("not saved"), "{}", result.message);
        assert_eq!(result.admin_password.as_deref(), Some("generated"));

        let result = setup_result("admin@example.com", "", "*.example.com", None);
        assert!(result.success);
        assert_eq!(result.admin_password, None);
    }
    #[test]
    fn the_text_output_celebrates_only_a_finished_setup() {
        let (title, headline) = closing(None);
        assert_eq!(title, "Setup Complete!");
        assert!(headline.contains("ready to use"), "{headline}");

        let failure = anyhow::anyhow!("the console allowlist was not saved");
        let (title, headline) = closing(Some(&failure));
        assert_eq!(title, "Setup Not Finished");
        assert!(headline.contains("not saved"), "{headline}");
        assert!(!headline.contains("ready to use"), "{headline}");
    }
}
