// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Recognising a Compose service that runs a database or cache server.
//!
//! Such a service often declares nothing that says it is long-running: no ports,
//! no healthcheck, only a plain `depends_on` entry elsewhere. Its image does, as
//! long as the service runs the server and not one of the clients the same image
//! ships (`pg_dump`, `redis-cli`, `mongosh`). Anything that is not clearly the
//! server is not recognised.

use yaml_serde::Value as YamlValue;

/// Images whose default command is a server, and how to tell that a command of
/// theirs still starts it.
struct Server {
    /// Repositories, without a registry or Docker Hub's `library/`.
    repositories: &'static [&'static str],
    binaries: &'static [&'static str],
    /// Options that make the binary do something else and exit, or leave the
    /// foreground, which ends the container.
    exits_with: &'static [&'static str],
    /// Short options that take a value, which can follow in the same argument.
    short_with_value: &'static str,
}

/// The entrypoint of every image here passes a command that starts with `-` to
/// the server.
const SERVERS: &[Server] = &[
    Server {
        repositories: &[
            "postgres",
            "postgis/postgis",
            "pgvector/pgvector",
            "timescale/timescaledb",
            "timescale/timescaledb-ha",
        ],
        binaries: &["postgres"],
        exits_with: &[
            "--version",
            "-V",
            "--help",
            "-?",
            "--describe-config",
            "-C",
            "--single",
            "--boot",
            "--check",
        ],
        short_with_value: "BcDdfhkNprStvW",
    },
    Server {
        repositories: &["mysql", "mariadb", "percona", "percona/percona-server"],
        binaries: &["mysqld", "mariadbd"],
        exits_with: &[
            "--version",
            "-V",
            "--help",
            "-?",
            "--initialize",
            "-I",
            "--initialize-insecure",
            "--bootstrap",
            "--validate-config",
            "--print-defaults",
            "--keyring-migration-source",
            "--keyring-migration-destination",
            "--daemonize",
            "-D",
        ],
        short_with_value: "#bChLPprTtuW",
    },
    Server {
        repositories: &["redis", "valkey/valkey"],
        binaries: &["redis-server", "valkey-server"],
        exits_with: &[
            "--version",
            "-v",
            "--help",
            "-h",
            "--test-memory",
            "--check-system",
            "--daemonize",
        ],
        short_with_value: "",
    },
    Server {
        repositories: &["mongo", "mongodb/mongodb-community-server"],
        binaries: &["mongod"],
        exits_with: &[
            "--version",
            "--help",
            "-h",
            "--fork",
            "--shutdown",
            "--repair",
        ],
        short_with_value: "f",
    },
    Server {
        repositories: &["memcached"],
        binaries: &["memcached"],
        exits_with: &[
            "--version",
            "-V",
            "--help",
            "-h",
            "--license",
            "-i",
            "--daemon",
            "-d",
        ],
        short_with_value: "aBbcDefIlmNnoPpRstUuY",
    },
];

/// The script the official images start through.
const ENTRYPOINT_SCRIPT: &str = "docker-entrypoint.sh";

/// The fields of one service that decide what its container runs. A later
/// Compose document replaces the ones it sets.
#[derive(Debug, Default)]
pub(super) struct ServiceProcess {
    image: Option<String>,
    /// Built from source: `image` then only names the result.
    built: bool,
    entrypoint: Option<YamlValue>,
    command: Option<YamlValue>,
}

impl ServiceProcess {
    pub(super) fn apply(&mut self, definition: &YamlValue) {
        // `null` leaves the image's own setting in place.
        let field = |key: &str| {
            definition
                .get(key)
                .filter(|value| !value.is_null())
                .cloned()
        };
        if let Some(image) = field("image") {
            self.image = image.as_str().map(str::to_string);
        }
        self.built |= field("build").is_some();
        self.entrypoint = field("entrypoint").or_else(|| self.entrypoint.take());
        self.command = field("command").or_else(|| self.command.take());
    }

    /// Whether this service clearly runs a database or cache server.
    pub(super) fn runs_database_server(&self) -> bool {
        if self.built {
            return false;
        }
        let Some(server) = self.image.as_deref().and_then(server_of) else {
            return false;
        };
        let command = match self.command.as_ref().map(arguments) {
            None => None,
            Some(Some(command)) => Some(command),
            Some(None) => return false,
        };
        match (&self.entrypoint, command) {
            (None, None) => true,
            (None, Some(command)) => server.is_started_by_image_command(&command),
            // Docker drops the image's command along with its entrypoint.
            (Some(entrypoint), command) => arguments(entrypoint).is_some_and(|mut argv| {
                argv.extend(command.unwrap_or_default());
                server.is_started_by(&argv)
            }),
        }
    }
}

impl Server {
    /// `command` as the arguments of the image's own entrypoint.
    fn is_started_by_image_command(&self, command: &[String]) -> bool {
        match command.first() {
            Some(first) if first.starts_with('-') => self.stays_running_with(command),
            _ => self.is_started_by(command),
        }
    }

    /// `argv` as the process Docker starts.
    fn is_started_by(&self, argv: &[String]) -> bool {
        let Some((program, rest)) = argv.split_first() else {
            return false;
        };
        let program = program.rsplit('/').next().unwrap_or(program);
        if self.binaries.contains(&program) {
            return self.stays_running_with(rest);
        }
        match (program, rest) {
            (ENTRYPOINT_SCRIPT, command) => self.is_started_by_image_command(command),
            ("sh" | "bash" | "ash", [flag, script]) if flag == "-c" => single_command(script)
                .is_some_and(|argv| self.expands_only_values(&argv) && self.is_started_by(&argv)),
            _ => false,
        }
    }

    /// Whether the shell variables in `argv` are all values, as in
    /// `--requirepass $PASSWORD`. Anywhere else one could hold an option.
    fn expands_only_values(&self, argv: &[String]) -> bool {
        argv.iter().enumerate().all(|(index, argument)| {
            let Some((before, _)) = argument.split_once('$') else {
                return true;
            };
            if before.starts_with('-') {
                return before.contains('=');
            }
            // The rest of a path, or the value of the option before it.
            !before.is_empty()
                || index
                    .checked_sub(1)
                    .and_then(|previous| argv.get(previous))
                    .is_some_and(|option| self.takes_next_argument(option))
        })
    }

    /// Whether `option` can take the argument after it as its value.
    fn takes_next_argument(&self, option: &str) -> bool {
        if option.starts_with("--") {
            return !option.contains('=');
        }
        option.starts_with('-')
            && option
                .chars()
                .last()
                .is_some_and(|letter| self.short_with_value.contains(letter))
    }

    fn stays_running_with(&self, options: &[String]) -> bool {
        !options.iter().any(|option| self.may_exit_with(option))
    }

    /// Whether `option` is one of `exits_with`, in any spelling the servers
    /// accept. A doubtful one counts, so its service is left alone.
    fn may_exit_with(&self, option: &str) -> bool {
        if option.starts_with("--") {
            // MySQL takes `_` for `-` in option names, and like memcached
            // accepts a name cut short.
            let name = option.split('=').next().unwrap_or(option);
            let name = name.replace('_', "-");
            return self.exits_with.iter().any(|exits| exits.starts_with(&name));
        }
        // Short options can be grouped (`-vd`), and the last one can carry its
        // value (`-Cmax_connections`, `-umemcache`).
        option.strip_prefix('-').is_some_and(|group| {
            group
                .chars()
                .find_map(|letter| {
                    if self.exits_with.contains(&format!("-{letter}").as_str()) {
                        Some(true)
                    } else if self.short_with_value.contains(letter) {
                        Some(false)
                    } else {
                        None
                    }
                })
                .unwrap_or(false)
        })
    }
}

fn server_of(image: &str) -> Option<&'static Server> {
    let repository = image_repository(image);
    SERVERS
        .iter()
        .find(|server| server.repositories.contains(&repository))
}

/// The repository of an image reference, without its registry, tag and digest,
/// nor the `library/` that Docker Hub and its mirrors put before official
/// images. An organisation stays: `example/postgres` is not `postgres`.
fn image_repository(image: &str) -> &str {
    let name = image.split('@').next().unwrap_or(image);
    // A `:` before the last `/` is a registry's port.
    let name = match name.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') => name,
        _ => name,
    };
    let path = match name.split_once('/') {
        Some((host, path)) if host.contains(['.', ':']) || host == "localhost" => path,
        _ => name,
    };
    ["library/", "docker/library/"]
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix))
        .unwrap_or(path)
}

/// A `command` or `entrypoint` as arguments; `None` when it cannot be read.
fn arguments(value: &YamlValue) -> Option<Vec<String>> {
    match value {
        YamlValue::String(line) => shlex::split(line),
        YamlValue::Sequence(items) => items
            .iter()
            .map(|item| match item {
                YamlValue::String(text) => Some(text.clone()),
                YamlValue::Number(number) => Some(number.to_string()),
                YamlValue::Bool(flag) => Some(flag.to_string()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// The arguments of a shell script that is one plain command, with or without
/// `exec`. One that could do anything else, even inside quotes, is refused.
fn single_command(script: &str) -> Option<Vec<String>> {
    if script.contains([';', '&', '|', '<', '>', '(', ')', '`', '#', '\n']) {
        return None;
    }
    let mut argv = shlex::split(script)?;
    if argv.first().is_some_and(|program| program == "exec") {
        argv.remove(0);
    }
    Some(argv)
}

#[cfg(test)]
mod tests;
