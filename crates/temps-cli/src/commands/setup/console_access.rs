// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The setup step that asks who may reach the console.
//!
//! Until an allowlist (the admin gate) is saved, anyone who reaches this
//! server gets the console's sign-in page. Setup is the moment the operator
//! knows the answer, so an interactive run asks and a scripted one takes
//! `--console-allowed-ip` / `--console-allowed-host`. Answering nothing
//! leaves the console as it was: a new install stays reachable, and an
//! allowlist that is already stored is never touched unless a flag replaces
//! it.

use std::io::{BufRead, Write};
use std::sync::Arc;

use colored::Colorize;
use serde::Serialize;
use temps_audit::AuditService;
use temps_core::admin_gate::{AdminGateConfig, AdminGateSource};
use temps_core::{AuditLogger, AuditOperation};
use temps_geo::{GeoIpService, IpAddressService, MockGeoIpService};

use crate::commands::serve::admin_gate_service::{
    self, AdminGateServiceError, AdminGateSettings, PreviousAdminGate, ADMIN_GATE_SETTINGS_HINT,
};

/// Recorded as the user agent of the audit entry: setup runs on the host with
/// database access, so there is no signed-in user or client to name.
const SETUP_USER_AGENT: &str = "temps setup (host command)";

/// Attempts at one question before setup goes on without an answer, so a
/// broken terminal cannot hold it in a loop.
const MAX_ATTEMPTS: usize = 5;

/// The allowlist flags of `temps setup`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ConsoleAccessArgs {
    /// Address or network (CIDR) that may open the console, for example
    /// 203.0.113.0/24. Repeat it or separate entries with commas. Everyone
    /// else gets a 404; deployed apps, webhooks and worker nodes are not
    /// affected. Replaces a stored list. Without it the console answers
    /// any address
    #[arg(long, value_delimiter = ',', value_name = "IP_OR_CIDR")]
    pub console_allowed_ip: Vec<String>,

    /// Host name the console answers on, for example console.example.com.
    /// Repeat it or separate entries with commas. Replaces a stored list.
    /// Without it the console answers any name, the server's bare IP included
    #[arg(long, value_delimiter = ',', value_name = "HOST")]
    pub console_allowed_host: Vec<String>,
}

/// Rules to store, already validated.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rules {
    ips: Vec<String>,
    hosts: Vec<String>,
}

impl Rules {
    fn is_empty(&self) -> bool {
        self.ips.is_empty() && self.hosts.is_empty()
    }
}

/// One entry of the host list: a bare name, as a `Host` header carries it.
/// The proxy compares names exactly, so a scheme, port or wildcard here would
/// silently match nothing and lock everyone out.
fn parse_host(raw: &str) -> Result<String, String> {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let is_name = !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        });
    if is_name {
        Ok(host)
    } else {
        Err(format!(
            "'{}' is not a host name: give only the name, such as console.example.com, without \
             https://, a port, a path or a wildcard",
            raw.trim()
        ))
    }
}

fn parse_ip(raw: &str) -> Result<String, String> {
    temps_core::admin_gate::parse_cidr(raw)
        .map(|net| net.to_string())
        .map_err(|error| error.to_string())
}

/// Validate a list, dropping blanks and repeats.
fn parse_list(
    raw: &[String],
    parse: fn(&str) -> Result<String, String>,
) -> Result<Vec<String>, String> {
    let mut parsed: Vec<String> = Vec::new();
    for entry in raw.iter().map(|entry| entry.trim()) {
        if entry.is_empty() {
            continue;
        }
        let entry = parse(entry)?;
        if !parsed.contains(&entry) {
            parsed.push(entry);
        }
    }
    Ok(parsed)
}

impl ConsoleAccessArgs {
    /// Refuse a malformed flag before setup changes anything.
    pub fn validate(&self) -> anyhow::Result<()> {
        self.rules().map(|_| ())
    }

    fn rules(&self) -> anyhow::Result<Rules> {
        Ok(Rules {
            ips: parse_list(&self.console_allowed_ip, parse_ip)
                .map_err(|error| anyhow::anyhow!("--console-allowed-ip: {error}"))?,
            hosts: parse_list(&self.console_allowed_host, parse_host)
                .map_err(|error| anyhow::anyhow!("--console-allowed-host: {error}"))?,
        })
    }
}

/// The rules as the gate stores them.
///
/// With an address list, `X-Forwarded-For` from this machine has to be
/// trusted: visitors reach the console through Temps' own proxy, so without
/// it the console would see every visitor as 127.0.0.1 and refuse them all.
/// Temps' proxy replaces the header, and nothing but a loopback peer is ever
/// believed.
fn to_settings(rules: &Rules) -> AdminGateSettings {
    AdminGateSettings {
        allowed_ips: rules.ips.clone(),
        allowed_hosts: rules.hosts.clone(),
        trust_forwarded_for: !rules.ips.is_empty(),
    }
}

/// The host part of the address the console is opened at, when it is a name.
fn console_host(external_url: Option<&str>) -> Option<String> {
    let url = url::Url::parse(external_url?).ok()?;
    match url.host()? {
        url::Host::Domain(name) => Some(name.to_ascii_lowercase()),
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => None,
    }
}

/// Ask one question until it gets a valid list. `None` when input ended or
/// stayed invalid: the caller then changes nothing.
fn ask_list(
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    question: &str,
    parse: fn(&str) -> Result<String, String>,
) -> std::io::Result<Option<Vec<String>>> {
    for _ in 0..MAX_ATTEMPTS {
        write!(output, "   {} ", question.bright_white().bold())?;
        output.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let entries: Vec<String> = line
            .split([',', ' ', '\t'])
            .map(|entry| entry.trim().to_string())
            .collect();
        match parse_list(&entries, parse) {
            Ok(parsed) => return Ok(Some(parsed)),
            Err(error) => writeln!(output, "   {} {error}", "✗".bright_red())?,
        }
    }
    Ok(None)
}

/// The interactive questions. `None` means "leave the console as it is".
fn ask_rules(
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    console_host: Option<&str>,
) -> std::io::Result<Option<Rules>> {
    writeln!(output)?;
    writeln!(
        output,
        "{}",
        "Who may open the console?".bright_white().bold()
    )?;
    writeln!(
        output,
        "   Right now anyone who reaches this server gets its sign-in page. You can limit it to\n   \
         networks (your office or VPN) and to host names. Deployed apps, webhooks and worker\n   \
         nodes keep working either way. Press Enter to skip a question."
    )?;
    let Some(ips) = ask_list(
        input,
        output,
        "Allowed addresses or networks, such as 203.0.113.0/24 (Enter for any):",
        parse_ip,
    )?
    else {
        return Ok(None);
    };
    let host_question = match console_host {
        Some(host) => format!("Allowed host names, such as {host} (Enter for any):"),
        None => "Allowed host names, such as console.example.com (Enter for any):".to_string(),
    };
    let Some(hosts) = ask_list(input, output, &host_question, parse_host)? else {
        return Ok(None);
    };
    let rules = Rules { ips, hosts };
    if rules.is_empty() {
        return Ok(None);
    }
    writeln!(output, "   {}", describe(&rules))?;
    for warning in warnings(&rules, console_host) {
        writeln!(output, "   {} {warning}", "⚠".bright_yellow())?;
    }
    write!(
        output,
        "   {} ",
        "Save this? Anyone else gets a 404 from the console. (y/N):"
            .bright_white()
            .bold()
    )?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes").then_some(rules))
}

fn describe(rules: &Rules) -> String {
    let who = if rules.ips.is_empty() {
        "any address".to_string()
    } else {
        rules.ips.join(", ")
    };
    let names = if rules.hosts.is_empty() {
        "any host name".to_string()
    } else {
        rules.hosts.join(", ")
    };
    format!("The console answers {who}, on {names}.")
}

/// What the operator should check before relying on these rules.
fn warnings(rules: &Rules, console_host: Option<&str>) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(host) = console_host {
        if !rules.hosts.is_empty() && !rules.hosts.iter().any(|allowed| allowed == host) {
            warnings.push(format!(
                "The console's own address uses {host}, which is not in the list: links to it \
                 will answer 404."
            ));
        }
    }
    if !rules.ips.is_empty()
        && !rules.ips.iter().any(|net| {
            net.parse::<ipnet::IpNet>().is_ok_and(|net| {
                net.contains(&std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST))
            })
        })
    {
        warnings.push(
            "This server's own address (127.0.0.1) is not in the list, so an SSH tunnel to the \
             console will not work. Add 127.0.0.1 if you rely on one and no other proxy runs on \
             this machine."
                .to_string(),
        );
    }
    warnings
}

/// Applied once setup has succeeded.
pub struct ConsoleAccessStep {
    pub args: ConsoleAccessArgs,
    pub database_url: Option<String>,
    pub interactive: bool,
    /// Keep stdout for the JSON result.
    pub json_output: bool,
}

const KEPT: &str = "The stored console allowlist stays as it is.";

/// Why the step did not finish.
#[derive(Debug, thiserror::Error)]
enum StepError {
    /// The operator chose rules, by flag or by answering, that are not stored.
    #[error(
        "Setup finished, but the console allowlist was not saved, so the console still answers \
         as before: {reason}"
    )]
    NotSaved { reason: String },
    #[error("could not check who may open the console: {reason}")]
    NotChecked { reason: String },
}

impl ConsoleAccessStep {
    /// Rules that cannot be stored fail setup: the operator asked for a
    /// closed console and must not be told it worked. Everything else only
    /// reports, since the console is then as reachable as before this step.
    pub fn run(self) -> anyhow::Result<()> {
        let rules = self.args.rules()?;
        match self.apply(rules) {
            Ok(lines) => {
                for line in lines {
                    self.print(&line);
                }
                Ok(())
            }
            Err(error @ StepError::NotSaved { .. }) => Err(error.into()),
            Err(error @ StepError::NotChecked { .. }) => {
                self.print(&format!("Warning: {error}"));
                Ok(())
            }
        }
    }

    fn print(&self, line: &str) {
        if self.json_output {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }

    fn apply(&self, requested: Rules) -> Result<Vec<String>, StepError> {
        if !requested.is_empty() {
            return self
                .connect()
                .map_err(|error| StepError::NotSaved {
                    reason: error.to_string(),
                })?
                .save(&requested, Some(&requested));
        }
        let not_checked = |error: anyhow::Error| StepError::NotChecked {
            reason: error.to_string(),
        };
        let connected = self.connect().map_err(not_checked)?;
        // A document this build cannot read may be restricting access; only
        // an explicit flag replaces it.
        if connected
            .stored()
            .map_err(not_checked)?
            .is_some_and(|current| !current.is_open())
        {
            return Ok(vec![KEPT.to_string()]);
        }
        let asked = if self.interactive {
            ask_rules(
                &mut std::io::stdin().lock(),
                &mut std::io::stdout(),
                connected.host.as_deref(),
            )
            .map_err(|error| not_checked(error.into()))?
        } else {
            None
        };
        match asked {
            // The questions already showed the warnings.
            Some(rules) => connected.save(&rules, None),
            None => Ok(vec![format!(
                "{} The console answers anyone who reaches this server. Limit it with \
                 `temps setup --console-allowed-ip` / `--console-allowed-host`, or under \
                 {ADMIN_GATE_SETTINGS_HINT}.",
                "⚠".bright_yellow()
            )]),
        }
    }

    fn connect(&self) -> anyhow::Result<Connected> {
        let database_url = crate::database_url_source::resolve_database_url(
            self.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::ThisProcess,
        )?
        .into_url();
        let runtime = tokio::runtime::Runtime::new()?;
        let db = runtime.block_on(temps_database::connect_without_migrations(&database_url))?;
        let external_url = runtime
            .block_on(super::load_existing_app_settings(db.as_ref()))?
            .and_then(|settings| settings.external_url);
        Ok(Connected {
            host: console_host(external_url.as_deref()),
            runtime,
            db,
        })
    }
}

/// The step's connection to the database it reads and stores the list in.
struct Connected {
    runtime: tokio::runtime::Runtime,
    db: Arc<sea_orm::DatabaseConnection>,
    /// The name the console is opened at.
    host: Option<String>,
}

impl Connected {
    fn stored(&self) -> anyhow::Result<Option<AdminGateSettings>> {
        Ok(self
            .runtime
            .block_on(admin_gate_service::load_stored(self.db.as_ref()))?)
    }

    /// Store `rules`. Given by flag they replace a stored list, and their
    /// warnings (`warn_about`) are still to be shown.
    fn save(&self, rules: &Rules, warn_about: Option<&Rules>) -> Result<Vec<String>, StepError> {
        let audit = audit_logger(self.db.clone());
        let replace = warn_about.is_some();
        if !self
            .runtime
            .block_on(store(self.db.as_ref(), &audit, rules, replace))
            .map_err(|error| StepError::NotSaved {
                reason: error.to_string(),
            })?
        {
            return Ok(vec![format!(
                "{} An allowlist was saved while you answered. {KEPT}",
                "⚠".bright_yellow()
            )]);
        }
        let mut lines = vec![format!(
            "{} Saved. {} A running server applies this within a minute, unless a TEMPS_ADMIN_* \
             variable is set on it: those replace the stored list.",
            "✓".bright_green(),
            describe(rules)
        )];
        lines.extend(
            warn_about
                .into_iter()
                .flat_map(|rules| warnings(rules, self.host.as_deref()))
                .map(|warning| format!("{} {warning}", "⚠".bright_yellow())),
        );
        Ok(lines)
    }
}

/// The audit record of an allowlist chosen at setup. Same operation type as a
/// change made in the console, so one filter finds both.
#[derive(Debug, Clone, Serialize)]
struct ConsoleAccessChosenAudit {
    source: &'static str,
    old_allowed_ips: Vec<String>,
    old_allowed_hosts: Vec<String>,
    old_trust_forwarded_for: bool,
    /// The stored document this replaced, when it could not be parsed.
    #[serde(skip_serializing_if = "Option::is_none")]
    old_unreadable_document: Option<String>,
    new_allowed_ips: Vec<String>,
    new_allowed_hosts: Vec<String>,
    new_trust_forwarded_for: bool,
}

impl AuditOperation for ConsoleAccessChosenAudit {
    fn operation_type(&self) -> String {
        "ADMIN_GATE_UPDATED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        SETUP_USER_AGENT
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// The audit sink of a one-shot command: no request, so no client address is
/// ever resolved and the geolocation reader is never consulted.
fn audit_logger(db: Arc<sea_orm::DatabaseConnection>) -> impl AuditLogger {
    let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
    let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
    AuditService::new(db, ip_service)
}

/// Store and audit `rules`; `false` when a stored list was kept because
/// `replace` does not allow writing over one.
async fn store(
    db: &sea_orm::DatabaseConnection,
    audit: &dyn AuditLogger,
    rules: &Rules,
    replace: bool,
) -> Result<bool, AdminGateServiceError> {
    let settings = to_settings(rules);
    // The server refuses to start on a stored list it cannot parse, so build
    // the live form first.
    AdminGateConfig::from_parts(
        &settings.allowed_ips,
        &settings.allowed_hosts,
        settings.trust_forwarded_for,
        AdminGateSource::Db,
    )?;
    let previous = if replace {
        admin_gate_service::persist_to_db(db, &settings).await?
    } else {
        match admin_gate_service::persist_over_open_gate(db, &settings).await? {
            (previous, true) => previous,
            (_, false) => return Ok(false),
        }
    };
    let (old, old_unreadable_document) = match previous {
        PreviousAdminGate::Rules(rules) => (rules.normalized(), None),
        PreviousAdminGate::Unreadable(raw) => (AdminGateSettings::default(), Some(raw)),
    };
    tracing::info!(
        allowed_ips = ?settings.allowed_ips,
        allowed_hosts = ?settings.allowed_hosts,
        "Stored the console allowlist chosen at setup"
    );
    let record = ConsoleAccessChosenAudit {
        source: "setup",
        old_allowed_ips: old.allowed_ips,
        old_allowed_hosts: old.allowed_hosts,
        old_trust_forwarded_for: old.trust_forwarded_for,
        old_unreadable_document,
        new_allowed_ips: settings.allowed_ips,
        new_allowed_hosts: settings.allowed_hosts,
        new_trust_forwarded_for: settings.trust_forwarded_for,
    };
    if let Err(error) = audit.create_audit_log(&record).await {
        tracing::error!("Failed to write ADMIN_GATE_UPDATED audit log: {error}");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingAudit(Mutex<Vec<(String, Option<i32>, String)>>);

    #[async_trait::async_trait]
    impl AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0.lock().unwrap().push((
                operation.operation_type(),
                operation.user_id(),
                operation.serialize()?,
            ));
            Ok(())
        }
    }

    fn args(ips: &[&str], hosts: &[&str]) -> ConsoleAccessArgs {
        ConsoleAccessArgs {
            console_allowed_ip: ips.iter().map(|ip| ip.to_string()).collect(),
            console_allowed_host: hosts.iter().map(|host| host.to_string()).collect(),
        }
    }

    fn answer(input: &str) -> (Option<Rules>, String) {
        let mut output = Vec::new();
        let rules = ask_rules(
            &mut input.as_bytes(),
            &mut output,
            Some("console.example.com"),
        )
        .unwrap();
        (rules, String::from_utf8(output).unwrap())
    }

    #[test]
    fn entries_are_normalized_and_bad_ones_refused() {
        let rules = args(
            &["203.0.113.5", " 10.0.0.0/8 ", "", "203.0.113.5/32"],
            &["Console.Example.com.", "console.example.com"],
        )
        .rules()
        .unwrap();
        assert_eq!(rules.ips, ["203.0.113.5/32", "10.0.0.0/8"]);
        assert_eq!(rules.hosts, ["console.example.com"]);

        assert!(args(&["office"], &[]).validate().is_err());
        // Each of these would be stored but never match a Host header.
        for host in [
            "https://console.example.com",
            "console.example.com:8443",
            "*.example.com",
            "console.example.com/login",
            "a..b",
        ] {
            assert!(args(&[], &[host]).validate().is_err(), "{host}");
        }
    }

    /// Without it the console sees every visitor as the local proxy and
    /// refuses them all.
    #[test]
    fn an_address_list_trusts_the_address_the_local_proxy_forwards() {
        let settings = to_settings(&args(&["203.0.113.0/24"], &[]).rules().unwrap());
        assert!(settings.trust_forwarded_for);
        let settings = to_settings(&args(&[], &["console.example.com"]).rules().unwrap());
        assert!(!settings.trust_forwarded_for);
    }

    #[test]
    fn enter_on_both_questions_changes_nothing() {
        assert_eq!(answer("\n\n").0, None);
        // Input that ends, as when setup's stdin is closed, does too.
        assert_eq!(answer("").0, None);
        assert_eq!(answer("203.0.113.0/24\n").0, None);
    }

    #[test]
    fn a_wrong_answer_is_asked_again_and_the_list_needs_a_yes() {
        let (rules, output) = answer("office\n203.0.113.0/24, 10.0.0.0/8\n\ny\n");
        assert_eq!(
            rules,
            Some(Rules {
                ips: vec!["203.0.113.0/24".into(), "10.0.0.0/8".into()],
                hosts: vec![],
            })
        );
        assert!(output.contains("office"), "{output}");
        assert!(output.contains("SSH tunnel"), "{output}");

        assert_eq!(answer("203.0.113.0/24\n\n\n").0, None);
        assert_eq!(answer("203.0.113.0/24\n\nno\n").0, None);
    }

    #[test]
    fn a_question_is_not_repeated_forever() {
        assert_eq!(answer(&"office\n".repeat(MAX_ATTEMPTS + 1)).0, None);
    }

    #[test]
    fn leaving_out_the_consoles_own_name_is_pointed_out() {
        let rules = args(&[], &["other.example.com"]).rules().unwrap();
        let found = warnings(&rules, Some("console.example.com"));
        assert!(found
            .iter()
            .any(|line| line.contains("console.example.com")));
        let rules = args(&["127.0.0.0/8"], &["console.example.com"])
            .rules()
            .unwrap();
        assert!(warnings(&rules, Some("console.example.com")).is_empty());
        assert_eq!(console_host(Some("https://203.0.113.7:8080")), None);
        assert_eq!(
            console_host(Some("https://Console.Example.com:8443/")).as_deref(),
            Some("console.example.com")
        );
    }

    /// A list somebody saved while the questions were being answered stays.
    #[tokio::test]
    async fn an_answer_does_not_replace_a_list_saved_in_the_meantime() {
        let now = chrono::Utc::now();
        for admin_gate in [
            serde_json::json!({"allowed_ips": ["192.0.2.1"]}),
            serde_json::json!({"allowed_ips": 3}),
        ] {
            let row = temps_entities::settings::Model {
                id: 1,
                data: serde_json::json!({"admin_gate": admin_gate}),
                created_at: now,
                updated_at: now,
            };
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row]])
                .into_connection();
            let audit = RecordingAudit::default();
            let rules = args(&["203.0.113.0/24"], &[]).rules().unwrap();
            assert!(!store(&db, &audit, &rules, false).await.unwrap());
            assert!(audit.0.lock().unwrap().is_empty());
            let writes = format!("{:?}", db.into_transaction_log());
            assert!(!writes.contains("UPDATE \\\"settings"), "{writes}");
        }
    }

    /// The operator chose rules, so being unable to store them is not a
    /// warning; being unable to look is.
    #[test]
    fn only_chosen_rules_that_are_not_stored_fail_setup() {
        let step = |args| ConsoleAccessStep {
            args,
            database_url: Some("postgres://temps@127.0.0.1:1/none".into()),
            interactive: false,
            json_output: true,
        };
        let error = step(args(&["203.0.113.0/24"], &[]))
            .run()
            .unwrap_err()
            .to_string();
        assert!(error.contains("allowlist was not saved"), "{error}");
        step(args(&[], &[])).run().unwrap();
    }

    /// By flag or by answering, a list the operator chose and the database
    /// refused is a failed setup.
    #[test]
    fn a_chosen_list_the_database_refuses_is_not_saved() {
        let rules = Rules {
            ips: vec!["203.0.113.0/24".to_string()],
            hosts: Vec::new(),
        };
        for warn_about in [Some(&rules), None] {
            let connected = Connected {
                runtime: tokio::runtime::Runtime::new().unwrap(),
                db: Arc::new(
                    MockDatabase::new(DatabaseBackend::Postgres)
                        .append_query_errors([sea_orm::DbErr::Custom("disk full".to_string())])
                        .into_connection(),
                ),
                host: None,
            };
            let error = connected.save(&rules, warn_about).unwrap_err();
            assert!(
                matches!(&error, StepError::NotSaved { reason } if reason.contains("disk full")),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn the_choice_is_stored_beside_other_settings_and_audited() {
        let now = chrono::Utc::now();
        let row = temps_entities::settings::Model {
            id: 1,
            data: serde_json::json!({
                "preview_domain": "apps.example.com",
                "admin_gate": {"allowed_ips": ["192.0.2.1"], "allowed_hosts": []},
            }),
            created_at: now,
            updated_at: now,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[row.clone()], [row]])
            .into_connection();
        let audit = RecordingAudit::default();
        let rules = args(&["203.0.113.0/24"], &["console.example.com"])
            .rules()
            .unwrap();
        assert!(store(&db, &audit, &rules, true).await.unwrap());

        let writes = db.into_transaction_log();
        let saved = writes
            .iter()
            .flat_map(|transaction| transaction.statements())
            .find(|statement| statement.sql.starts_with("UPDATE "))
            .and_then(|statement| {
                statement
                    .values
                    .as_ref()?
                    .0
                    .iter()
                    .find_map(|value| match value {
                        sea_orm::sea_query::Value::Json(Some(data)) => Some(data.as_ref().clone()),
                        _ => None,
                    })
            })
            .expect("settings update");
        assert_eq!(saved["preview_domain"], "apps.example.com");
        assert_eq!(
            saved["admin_gate"],
            serde_json::json!({
                "allowed_ips": ["203.0.113.0/24"],
                "allowed_hosts": ["console.example.com"],
                "trust_forwarded_for": true,
            })
        );

        let entries = audit.0.lock().unwrap();
        assert_eq!(entries.len(), 1);
        let (operation, user, body) = &entries[0];
        assert_eq!(operation, "ADMIN_GATE_UPDATED");
        assert_eq!(*user, None);
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["source"], "setup");
        assert_eq!(body["old_allowed_ips"][0], "192.0.2.1/32");
        assert_eq!(body["new_allowed_ips"][0], "203.0.113.0/24");
    }
}
