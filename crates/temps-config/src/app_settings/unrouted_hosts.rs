// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a name under the application domain that no application uses answers.

use super::*;

/// The most hostnames [`UnroutedHostSettings::allowed_hosts`] may list.
const MAX_UNROUTED_ALLOWED_HOSTS: usize = 100;

/// What the proxy does with a hostname under the application (preview) domain
/// that routes to nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct UnroutedHostSettings {
    /// Answer 404 on such a hostname instead of serving the Temps console
    /// and API on it. Temps' own hostnames (the console, internal and public
    /// ingress URLs, the domain's apex and the admin gate's allowed hosts)
    /// are never blocked. Takes effect once the external URL is set: until
    /// then any of these names may be the console's.
    pub block: bool,
    /// Further hostnames under the application domain that keep reaching
    /// Temps while `block` is on, e.g. an extra address workers use. Exact
    /// names, without scheme or port.
    #[schema(max_items = 100, example = json!(["temps-workers.apps.example.com"]))]
    pub allowed_hosts: Vec<String>,
}

impl Default for UnroutedHostSettings {
    fn default() -> Self {
        Self {
            block: true,
            allowed_hosts: Vec::new(),
        }
    }
}

/// Why [`UnroutedHostSettings::allowed_hosts`] was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnroutedHostSettingsError {
    #[error("'{host}' is not a hostname: list exact names such as temps.example.com, without a scheme, port, path or wildcard")]
    InvalidHost { host: String },
    #[error("{count} hostnames are listed; at most {max} are allowed")]
    TooManyHosts { count: usize, max: usize },
}

fn normalized_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn is_hostname(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        })
}

impl UnroutedHostSettings {
    /// Trim, lowercase and deduplicate the allowed hosts; blank entries are
    /// dropped and anything that is not an exact hostname is refused.
    pub fn normalize(&mut self) -> Result<(), UnroutedHostSettingsError> {
        let mut hosts: Vec<String> = Vec::new();
        for entry in &self.allowed_hosts {
            let host = normalized_host(entry);
            if host.is_empty() {
                continue;
            }
            if !is_hostname(&host) {
                return Err(UnroutedHostSettingsError::InvalidHost {
                    host: entry.trim().to_string(),
                });
            }
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
        if hosts.len() > MAX_UNROUTED_ALLOWED_HOSTS {
            return Err(UnroutedHostSettingsError::TooManyHosts {
                count: hosts.len(),
                max: MAX_UNROUTED_ALLOWED_HOSTS,
            });
        }
        self.allowed_hosts = hosts;
        Ok(())
    }

    /// Runs for requests the console would answer, so it allocates nothing:
    /// the list is stored normalized (see [`Self::normalize`]).
    fn allows(&self, host: &str) -> bool {
        let host = host.trim().trim_end_matches('.');
        self.allowed_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(host))
    }
}

impl AppSettings {
    /// Hostname workers and containers call Temps on, from `internal_url`
    /// (or the process's fallback, see [`AppSettings::resolve_internal_url`]).
    pub fn internal_hostname(&self) -> Option<String> {
        // The port only completes the default, which is never a public name.
        let raw = self.resolve_internal_url(0);
        let candidate = if raw.contains("://") {
            raw
        } else {
            format!("http://{raw}")
        };
        url::Url::parse(&candidate)
            .ok()?
            .host_str()
            .map(normalized_host)
    }

    /// Whether `host`, which routes to nothing, must answer 404 rather than
    /// the console: an application host (see
    /// [`AppSettings::is_application_host`]) the operator did not allow, while
    /// the block is on.
    ///
    /// Without an external URL Temps cannot tell which name under the domain
    /// is the console's, so none is blocked: a fresh install must not lose
    /// the console on the name its operator opens it with.
    pub fn blocks_unrouted_host(&self, host: &str) -> bool {
        self.unrouted_hosts.block
            && !self.unrouted_hosts.allows(host)
            && self.is_application_host(host)
            && self.console_hostname().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> AppSettings {
        AppSettings {
            external_url: Some("https://temps.apps.example.com".to_string()),
            internal_url: Some("https://Temps-Internal.apps.example.com:8443/".to_string()),
            preview_domain: "*.apps.example.com".to_string(),
            ..AppSettings::default()
        }
    }

    #[test]
    fn the_internal_url_is_not_an_application_host() {
        let settings = settings();
        assert_eq!(
            settings.internal_hostname().as_deref(),
            Some("temps-internal.apps.example.com")
        );
        assert!(!settings.is_application_host("temps-internal.apps.example.com"));
        assert!(!settings.blocks_unrouted_host("Temps-Internal.apps.example.com."));
        assert!(settings.blocks_unrouted_host("gone.apps.example.com"));
    }

    #[test]
    fn a_bare_internal_host_is_recognised_too() {
        let settings = AppSettings {
            internal_url: Some("temps-internal.apps.example.com:8443".to_string()),
            ..settings()
        };
        assert!(!settings.blocks_unrouted_host("temps-internal.apps.example.com"));
    }

    #[test]
    fn allowed_hosts_are_exact_names() {
        let mut settings = settings();
        settings.unrouted_hosts.allowed_hosts = vec!["workers.apps.example.com".to_string()];
        assert!(!settings.blocks_unrouted_host("Workers.Apps.Example.com."));
        assert!(settings.blocks_unrouted_host("a.workers.apps.example.com"));
        assert!(settings.blocks_unrouted_host("gone.apps.example.com"));
    }

    #[test]
    fn the_block_can_be_turned_off() {
        let mut settings = settings();
        settings.unrouted_hosts.block = false;
        assert!(!settings.blocks_unrouted_host("gone.apps.example.com"));
    }

    /// `temps setup --wildcard-domain` without `--external-url`: the operator
    /// may open the console on any name under the domain.
    #[test]
    fn nothing_is_blocked_until_the_external_url_is_set() {
        for external_url in [None, Some(String::new()), Some("   ".to_string())] {
            let mut settings = AppSettings {
                external_url,
                ..settings()
            };
            assert!(settings.unrouted_hosts.block);
            assert!(!settings.blocks_unrouted_host("temps.apps.example.com"));
            assert!(!settings.blocks_unrouted_host("gone.apps.example.com"));

            settings.external_url = Some("https://temps.apps.example.com".to_string());
            assert!(!settings.blocks_unrouted_host("temps.apps.example.com"));
            assert!(settings.blocks_unrouted_host("gone.apps.example.com"));
        }
    }

    #[test]
    fn a_settings_row_without_the_section_keeps_the_block_on() {
        let stored: AppSettings = serde_json::from_value(serde_json::json!({
            "preview_domain": "apps.example.com",
            "unrouted_hosts": { "allowed_hosts": ["workers.apps.example.com"] }
        }))
        .unwrap();
        assert!(stored.unrouted_hosts.block);
        let empty: AppSettings = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty.unrouted_hosts, UnroutedHostSettings::default());
        assert!(UnroutedHostSettings::default().block);
    }

    #[test]
    fn the_schema_states_the_host_limit() {
        let schema =
            serde_json::to_value(<UnroutedHostSettings as utoipa::PartialSchema>::schema())
                .unwrap();
        assert_eq!(
            schema["properties"]["allowed_hosts"]["maxItems"],
            MAX_UNROUTED_ALLOWED_HOSTS
        );
    }

    #[test]
    fn allowed_hosts_are_normalized_and_checked() {
        let mut hosts = UnroutedHostSettings {
            block: true,
            allowed_hosts: vec![
                " Workers.Example.com. ".to_string(),
                "workers.example.com".to_string(),
                String::new(),
            ],
        };
        hosts.normalize().unwrap();
        assert_eq!(hosts.allowed_hosts, ["workers.example.com"]);

        let long_label = "a".repeat(64);
        for invalid in [
            "https://workers.example.com",
            "workers.example.com:8443",
            "workers.example.com/path",
            "*.example.com",
            "a..example.com",
            "-a.example.com",
            "a b.example.com",
            long_label.as_str(),
        ] {
            let mut hosts = UnroutedHostSettings {
                block: true,
                allowed_hosts: vec![invalid.to_string()],
            };
            assert_eq!(
                hosts.normalize(),
                Err(UnroutedHostSettingsError::InvalidHost {
                    host: invalid.to_string()
                })
            );
        }

        let mut many = UnroutedHostSettings {
            block: true,
            allowed_hosts: (0..=MAX_UNROUTED_ALLOWED_HOSTS)
                .map(|index| format!("h{index}.example.com"))
                .collect(),
        };
        assert!(matches!(
            many.normalize(),
            Err(UnroutedHostSettingsError::TooManyHosts { count, max })
                if count == max + 1
        ));
    }
}
