// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reading the policy file. Every rule here fails closed: a file this binary
//! cannot understand in full refuses to start the process, because reading a
//! typo as "deny nothing" would remove a restriction without anyone noticing.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::de::IntoDeserializer;
use serde::Deserialize;
use temps_entities::compose_security::ComposeSecurityCheck;

use crate::error::HostPolicyError;
use crate::policy::{ComposePins, HostCapability, HostPolicy, ALL_COMPOSE_CHECKS};

/// Where the file is read from when `--host-policy` is not given.
pub const DEFAULT_HOST_POLICY_PATH: &str = "/etc/temps/host-policy.toml";

/// The newest file `version` this binary understands.
pub const SUPPORTED_VERSION: u32 = 1;

/// The largest file read. A policy is two short lists; anything larger is not
/// a policy, and the read is bounded so a wrong path cannot fill memory.
pub const MAX_HOST_POLICY_FILE_BYTES: u64 = 64 * 1024;

impl HostPolicy {
    /// Load the policy for this process, once, at startup.
    ///
    /// `explicit` is the `--host-policy` flag. With it, the file must exist.
    /// Without it, [`DEFAULT_HOST_POLICY_PATH`] is read if present, and its
    /// absence means no restrictions: the behaviour of an install that never
    /// created the file.
    pub fn load(explicit: Option<&Path>) -> Result<Self, HostPolicyError> {
        Self::load_from(explicit, Path::new(DEFAULT_HOST_POLICY_PATH))
    }

    /// [`Self::load`] with the default path injected, so the rule for an
    /// absent default file is testable without writing under `/etc`.
    pub fn load_from(
        explicit: Option<&Path>,
        default_path: &Path,
    ) -> Result<Self, HostPolicyError> {
        match explicit {
            Some(path) => match open(path)? {
                Some(file) => read_policy(path, file),
                None => Err(HostPolicyError::Missing {
                    path: path.to_path_buf(),
                }),
            },
            None => match open(default_path)? {
                Some(file) => read_policy(default_path, file),
                None => Ok(Self::default_absent(default_path)),
            },
        }
    }

    /// Parse a policy from TOML text, as if read from `path`. The permission
    /// rules belong to the file and are not checked here.
    pub fn parse(path: &Path, text: &str) -> Result<Self, HostPolicyError> {
        let table: toml::Table =
            toml::from_str(text).map_err(|error| HostPolicyError::InvalidToml {
                path: path.to_path_buf(),
                reason: error.to_string(),
            })?;

        let mut version = None;
        let mut deny_present = false;
        let mut denied = None;
        let mut compose_pins = None;

        for (key, value) in &table {
            match key.as_str() {
                "version" => version = Some(parse_version(path, value)?),
                "deny" => {
                    deny_present = true;
                    let deny = value
                        .as_table()
                        .ok_or_else(|| invalid(path, "deny", "a table"))?;
                    for (deny_key, deny_value) in deny {
                        match deny_key.as_str() {
                            "capabilities" => {
                                denied = Some(parse_capabilities(path, deny_value)?);
                            }
                            "compose_exceptions" => {
                                compose_pins = Some(parse_compose_pins(path, deny_value)?);
                            }
                            other => {
                                return Err(HostPolicyError::UnknownKey {
                                    path: path.to_path_buf(),
                                    key: format!("deny.{other}"),
                                })
                            }
                        }
                    }
                }
                other => {
                    return Err(HostPolicyError::UnknownKey {
                        path: path.to_path_buf(),
                        key: other.to_string(),
                    })
                }
            }
        }

        // Checked after the walk so an unknown key is reported as such even
        // in a file that also lacks its version.
        if version.is_none() {
            return Err(HostPolicyError::MissingVersion {
                path: path.to_path_buf(),
                supported: SUPPORTED_VERSION,
            });
        }

        // A file cut off after a complete line is still valid TOML. Every key
        // is required, so one that lost its end never denies less than it was
        // written to: an operator who wants an empty group writes `[]`.
        let missing = |key| HostPolicyError::MissingKey {
            path: path.to_path_buf(),
            key,
        };
        if !deny_present {
            return Err(missing("[deny]"));
        }
        Ok(Self::from_file(
            path,
            denied.ok_or_else(|| missing("deny.capabilities"))?,
            compose_pins.ok_or_else(|| missing("deny.compose_exceptions"))?,
        ))
    }
}

/// Open `path`, or `None` when nothing exists there. Any other failure
/// (permission denied, a broken symlink, an I/O error) is an error: only a
/// path that is plainly absent may mean "no file".
///
/// The path is examined before it is opened, so a FIFO or a device is
/// refused rather than blocking startup in `open(2)`, and a link to a missing
/// target is told apart from an absent path (both make `open` fail with
/// `NotFound`). The link may be the file or any directory above it. [`read_policy`] checks the opened handle again, so the file
/// checked is still the file read.
fn open(path: &Path) -> Result<Option<std::fs::File>, HostPolicyError> {
    let unreadable = |source| HostPolicyError::Unreadable {
        path: path.to_path_buf(),
        source,
    };
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match broken_link_above(path).map_err(unreadable)? {
                Some(link) => Err(HostPolicyError::BrokenSymlink {
                    path: path.to_path_buf(),
                    link,
                }),
                None => Ok(None),
            }
        }
        Err(source) => return Err(unreadable(source)),
    }
    let target = match std::fs::metadata(path) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(HostPolicyError::BrokenSymlink {
                path: path.to_path_buf(),
                link: path.to_path_buf(),
            })
        }
        Err(source) => return Err(unreadable(source)),
    };
    if !target.is_file() {
        return Err(HostPolicyError::NotAFile {
            path: path.to_path_buf(),
        });
    }
    std::fs::File::open(path).map(Some).map_err(unreadable)
}

/// The link that hides `path`, when the deepest directory above it that has an
/// entry is a link to nothing. The policy may well exist behind it (a disk not
/// mounted yet, a renamed directory), so the path is not plainly absent.
fn broken_link_above(path: &Path) -> std::io::Result<Option<PathBuf>> {
    let absent = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    for directory in path.ancestors().skip(1) {
        match std::fs::symlink_metadata(directory) {
            Err(error) if absent(&error) => continue,
            Err(error) => return Err(error),
            Ok(_) => {
                return match std::fs::metadata(directory) {
                    Ok(_) => Ok(None),
                    Err(error) if absent(&error) => Ok(Some(directory.to_path_buf())),
                    Err(error) => Err(error),
                }
            }
        }
    }
    Ok(None)
}

/// Check and read an opened file. The metadata comes from the open handle,
/// not from the path, so the file checked is the file read.
fn read_policy(path: &Path, file: std::fs::File) -> Result<HostPolicy, HostPolicyError> {
    let unreadable = |source| HostPolicyError::Unreadable {
        path: path.to_path_buf(),
        source,
    };
    let metadata = file.metadata().map_err(unreadable)?;
    if !metadata.is_file() {
        return Err(HostPolicyError::NotAFile {
            path: path.to_path_buf(),
        });
    }
    ensure_not_writable_by_others(path, &metadata)?;
    crate::trusted_path::ensure_trusted(path)?;
    if metadata.len() > MAX_HOST_POLICY_FILE_BYTES {
        return Err(HostPolicyError::TooLarge {
            path: path.to_path_buf(),
            bytes: metadata.len(),
            limit: MAX_HOST_POLICY_FILE_BYTES,
        });
    }

    // Bounded even though the length was just checked: the file can grow
    // between the two calls.
    let mut bytes = Vec::new();
    file.take(MAX_HOST_POLICY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() as u64 > MAX_HOST_POLICY_FILE_BYTES {
        return Err(HostPolicyError::TooLarge {
            path: path.to_path_buf(),
            bytes: bytes.len() as u64,
            limit: MAX_HOST_POLICY_FILE_BYTES,
        });
    }
    let text = String::from_utf8(bytes).map_err(|error| HostPolicyError::InvalidToml {
        path: path.to_path_buf(),
        reason: format!("the file is not UTF-8 text: {error}"),
    })?;
    HostPolicy::parse(path, &text)
}

/// A file group or others can write is a file that someone other than its
/// owner can use to lift the restrictions, so it is not trusted.
#[cfg(unix)]
fn ensure_not_writable_by_others(
    path: &Path,
    metadata: &std::fs::Metadata,
) -> Result<(), HostPolicyError> {
    use std::os::unix::fs::PermissionsExt;

    let mode = metadata.permissions().mode() & 0o7777;
    if mode & 0o022 != 0 {
        return Err(HostPolicyError::WritableByOthers {
            path: path.to_path_buf(),
            mode,
        });
    }
    Ok(())
}

/// Platforms without Unix permission bits have no group or other write bit to
/// check; the file's access control is the operator's to set there.
#[cfg(not(unix))]
fn ensure_not_writable_by_others(
    _path: &Path,
    _metadata: &std::fs::Metadata,
) -> Result<(), HostPolicyError> {
    Ok(())
}

fn invalid(path: &Path, key: &str, expected: &'static str) -> HostPolicyError {
    HostPolicyError::InvalidValue {
        path: path.to_path_buf(),
        key: key.to_string(),
        expected,
    }
}

fn parse_version(path: &Path, value: &toml::Value) -> Result<u32, HostPolicyError> {
    let version = value
        .as_integer()
        .ok_or_else(|| invalid(path, "version", "a whole number"))?;
    if version < 1 {
        return Err(invalid(path, "version", "1 or greater"));
    }
    // A newer file may ask for restrictions this binary cannot enforce.
    // Starting anyway would drop them silently, most likely after a downgrade.
    if version > i64::from(SUPPORTED_VERSION) {
        return Err(HostPolicyError::UnsupportedVersion {
            path: path.to_path_buf(),
            version,
            supported: SUPPORTED_VERSION,
        });
    }
    Ok(SUPPORTED_VERSION)
}

/// The strings of a list entry, or an error naming the key.
fn string_list<'a>(
    path: &Path,
    key: &str,
    value: &'a toml::Value,
) -> Result<Vec<&'a str>, HostPolicyError> {
    let expected = "a list of names";
    value
        .as_array()
        .ok_or_else(|| invalid(path, key, expected))?
        .iter()
        .map(|entry| entry.as_str().ok_or_else(|| invalid(path, key, expected)))
        .collect()
}

fn parse_capabilities(
    path: &Path,
    value: &toml::Value,
) -> Result<BTreeSet<HostCapability>, HostPolicyError> {
    string_list(path, "deny.capabilities", value)?
        .into_iter()
        .map(|name| {
            let capability = HostCapability::from_name(name).ok_or_else(|| {
                HostPolicyError::UnknownCapability {
                    path: path.to_path_buf(),
                    name: name.to_string(),
                    known: HostCapability::known_names_for_error(),
                }
            })?;
            // A known name this binary has no checks for is refused as loudly
            // as an unknown one: either way the line would deny nothing.
            if !capability.is_enforced() {
                return Err(HostPolicyError::CapabilityNotEnforced {
                    path: path.to_path_buf(),
                    name: name.to_string(),
                    enforced: HostCapability::enforced_names_for_error(),
                });
            }
            Ok(capability)
        })
        .collect()
}

fn parse_compose_pins(path: &Path, value: &toml::Value) -> Result<ComposePins, HostPolicyError> {
    let mut all = false;
    let mut checks = BTreeSet::new();
    for name in string_list(path, "deny.compose_exceptions", value)? {
        if name == ALL_COMPOSE_CHECKS {
            all = true;
            continue;
        }
        // The check's own serde names are the catalog, so a check added to
        // the enum is accepted here with no second list to keep in step.
        let deserializer: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
            name.into_deserializer();
        let check = ComposeSecurityCheck::deserialize(deserializer).map_err(|_| {
            HostPolicyError::UnknownComposeCheck {
                path: path.to_path_buf(),
                name: name.to_string(),
            }
        })?;
        checks.insert(check);
    }
    // Every name is validated before `all` wins, so a typo next to `all`
    // is still reported.
    Ok(if all {
        ComposePins::All
    } else {
        ComposePins::Checks(checks)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::HostPolicySource;
    use std::path::PathBuf;

    const FULL: &str = r#"
version = 1

[deny]
capabilities = []
compose_exceptions = ["privileged", "docker_socket", "capabilities", "devices", "host_network", "host_pid", "host_ipc", "bind_mounts"]
"#;

    /// Write `content` to a policy file in a fresh directory with `mode`.
    fn write_policy(content: &str, mode: u32) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host-policy.toml");
        std::fs::write(&path, content).unwrap();
        set_mode(&path, mode);
        (dir, path)
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(not(unix))]
    fn set_mode(_path: &Path, _mode: u32) {}

    fn parse(text: &str) -> Result<HostPolicy, HostPolicyError> {
        HostPolicy::parse(Path::new("/etc/temps/host-policy.toml"), text)
    }

    // --- The loading table (ADR-135 §2), one test per row ---

    #[test]
    fn default_path_absent_means_no_restrictions() {
        let dir = tempfile::tempdir().unwrap();
        let default_path = dir.path().join("host-policy.toml");
        let policy = HostPolicy::load_from(None, &default_path).unwrap();
        assert!(policy.is_unrestricted());
        assert_eq!(
            policy.source(),
            &HostPolicySource::DefaultAbsent(default_path)
        );
        // Identical in effect to a process that reads no file at all.
        assert_eq!(
            policy.compose_pins(),
            HostPolicy::unrestricted().compose_pins()
        );
        assert_eq!(policy.denied_capabilities().count(), 0);
    }

    #[test]
    fn default_path_present_is_loaded_under_the_same_rules() {
        let (_dir, path) = write_policy(FULL, 0o600);
        let policy = HostPolicy::load_from(None, &path).unwrap();
        assert!(policy.compose_pins().pins(ComposeSecurityCheck::Privileged));
        assert_eq!(policy.source(), &HostPolicySource::File(path.clone()));

        // A broken default file refuses to start too: it is not skipped.
        std::fs::write(&path, "version = 1\n[deny]\ncapabilities = [\"nope\"]\n").unwrap();
        assert!(matches!(
            HostPolicy::load_from(None, &path),
            Err(HostPolicyError::UnknownCapability { .. })
        ));
    }

    #[test]
    fn explicit_path_absent_refuses_to_start_naming_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.toml");
        let default_path = dir.path().join("default.toml");
        let error = HostPolicy::load_from(Some(&missing), &default_path).unwrap_err();
        assert!(matches!(&error, HostPolicyError::Missing { path } if path == &missing));
        assert!(
            error.to_string().contains(&missing.display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn explicit_path_wins_over_a_default_file() {
        let (_explicit_dir, explicit) = write_policy(
            "version = 1\n[deny]\ncapabilities = []\ncompose_exceptions = [\"extends\"]\n",
            0o600,
        );
        let (_default_dir, default_path) = write_policy(FULL, 0o600);
        let policy = HostPolicy::load_from(Some(&explicit), &default_path).unwrap();
        assert!(policy.compose_pins().pins(ComposeSecurityCheck::Extends));
        assert!(!policy.compose_pins().pins(ComposeSecurityCheck::Privileged));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_refuses_to_start_naming_the_path() {
        let (_dir, path) = write_policy(FULL, 0o000);
        if std::fs::read(&path).is_ok() {
            // Running as root: no mode makes a file unreadable.
            return;
        }
        let error = HostPolicy::load_from(Some(&path), Path::new("/nonexistent")).unwrap_err();
        assert!(matches!(&error, HostPolicyError::Unreadable { path: at, .. } if at == &path));
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );
        // The same file at the default path is not read as "no file".
        assert!(matches!(
            HostPolicy::load_from(None, &path),
            Err(HostPolicyError::Unreadable { .. })
        ));
    }

    #[test]
    fn a_directory_at_the_path_refuses_to_start() {
        let dir = tempfile::tempdir().unwrap();
        let error = HostPolicy::load_from(Some(dir.path()), Path::new("/nonexistent")).unwrap_err();
        assert!(matches!(error, HostPolicyError::NotAFile { .. }), "{error}");
    }

    /// A link to a missing file at the default path is not "no file": it
    /// would otherwise turn a policy the operator meant to install into none.
    #[cfg(unix)]
    #[test]
    fn a_broken_symlink_at_the_default_path_refuses_to_start() {
        let dir = tempfile::tempdir().unwrap();
        let default_path = dir.path().join("host-policy.toml");
        std::os::unix::fs::symlink(dir.path().join("missing.toml"), &default_path).unwrap();
        let error = HostPolicy::load_from(None, &default_path).unwrap_err();
        assert!(
            matches!(&error, HostPolicyError::BrokenSymlink { path, link }
                if path == &default_path && link == &default_path),
            "{error}"
        );
        assert!(error.to_string().contains("host-policy.toml"), "{error}");
    }

    /// The same for a directory on the way: `/etc/temps` linked to a disk that
    /// is not mounted yet hides the policy, it does not remove it.
    #[cfg(unix)]
    #[test]
    fn a_broken_symlink_above_the_default_path_refuses_to_start() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("temps");
        std::os::unix::fs::symlink(dir.path().join("not-mounted"), &link).unwrap();
        for default_path in [
            link.join("host-policy.toml"),
            link.join("nested/host-policy.toml"),
        ] {
            let error = HostPolicy::load_from(None, &default_path).unwrap_err();
            assert!(
                matches!(&error, HostPolicyError::BrokenSymlink { path, link: at }
                    if path == &default_path && at == &link),
                "{error}"
            );
            assert!(
                error.to_string().contains(&link.display().to_string()),
                "{error}"
            );
        }
    }

    /// A working link to a directory without the file, and a directory that
    /// was never created, are both an install with no policy file.
    #[cfg(unix)]
    #[test]
    fn an_absent_file_behind_a_working_link_or_no_directory_restricts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("temps");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for default_path in [
            link.join("host-policy.toml"),
            dir.path().join("never-created/host-policy.toml"),
        ] {
            let policy = HostPolicy::load_from(None, &default_path).unwrap();
            assert_eq!(
                policy.source(),
                &crate::policy::HostPolicySource::DefaultAbsent(default_path)
            );
        }
    }

    /// A FIFO is refused from its type, without opening it: opening one with
    /// no writer would block startup.
    #[cfg(unix)]
    #[test]
    fn a_fifo_at_the_path_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host-policy.toml");
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let error = HostPolicy::load_from(Some(&path), Path::new("/nonexistent")).unwrap_err();
        assert!(matches!(error, HostPolicyError::NotAFile { .. }), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_valid_file_is_followed() {
        let (dir, target) = write_policy(
            "version = 1\n[deny]\ncapabilities = [\"self_update\"]\ncompose_exceptions = []\n",
            0o600,
        );
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let policy = HostPolicy::load_from(None, &link).unwrap();
        assert!(policy.denies(crate::HostCapability::SelfUpdate));
    }

    #[test]
    fn invalid_toml_refuses_to_start_naming_the_path_and_the_parse_error() {
        let (_dir, path) = write_policy("version = 1\n[deny\ncapabilities = [", 0o600);
        let error = HostPolicy::load_from(Some(&path), Path::new("/nonexistent")).unwrap_err();
        let HostPolicyError::InvalidToml { path: at, reason } = &error else {
            panic!("expected InvalidToml, got {error}");
        };
        assert_eq!(at, &path);
        assert!(!reason.is_empty());
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn an_unknown_key_refuses_to_start_naming_the_key() {
        for (text, key) in [
            ("version = 1\nallow = []\n", "allow"),
            (
                "version = 1\n[deny]\ncapabilties = [\"sandboxes\"]\n",
                "deny.capabilties",
            ),
            ("version = 1\n[allow]\ncapabilities = []\n", "allow"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(
                matches!(&error, HostPolicyError::UnknownKey { key: found, .. } if found == key),
                "{text:?}: {error}"
            );
            assert!(error.to_string().contains(key), "{error}");
        }
    }

    #[test]
    fn an_unknown_capability_refuses_to_start_naming_it() {
        let error = parse("version = 1\n[deny]\ncapabilities = [\"sandbox\"]\n").unwrap_err();
        let HostPolicyError::UnknownCapability { name, known, .. } = &error else {
            panic!("expected UnknownCapability, got {error}");
        };
        assert_eq!(name, "sandbox");
        assert!(known.contains("sandboxes"), "{known}");
        assert!(error.to_string().contains("`sandbox`"), "{error}");
    }

    /// A capability in the catalog whose handler and execution-site checks
    /// are not in this binary must not load as if it were enforced.
    #[test]
    fn a_capability_this_binary_does_not_enforce_refuses_to_start_naming_it() {
        for capability in HostCapability::ALL {
            if capability.is_enforced() {
                continue;
            }
            let text = format!(
                "version = 1\n[deny]\ncapabilities = [\"{}\"]\ncompose_exceptions = [\"privileged\"]\n",
                capability.as_str()
            );
            let error = parse(&text).unwrap_err();
            assert!(
                matches!(&error, HostPolicyError::CapabilityNotEnforced { name, .. } if name == capability.as_str()),
                "{capability}: {error}"
            );
            let message = error.to_string();
            assert!(message.contains(capability.as_str()), "{message}");
            assert!(message.contains("does not enforce"), "{message}");
            // It says what this version does enforce, so the operator knows
            // what they can write instead.
            assert!(message.contains("container_exec"), "{message}");
        }
    }

    /// Every capability the loader accepts is one the binary enforces, so a
    /// loaded policy never carries a denial nothing checks.
    #[test]
    fn a_loaded_policy_only_ever_denies_enforced_capabilities() {
        for capability in HostCapability::ALL {
            let text = format!(
                "version = 1\n[deny]\ncapabilities = [\"{}\"]\ncompose_exceptions = []\n",
                capability.as_str()
            );
            match parse(&text) {
                Ok(policy) => {
                    assert!(capability.is_enforced(), "{capability}");
                    assert!(policy.denies(capability), "{capability}");
                }
                Err(error) => {
                    assert!(!capability.is_enforced(), "{capability}: {error}");
                }
            }
        }
    }

    #[test]
    fn an_unknown_compose_check_refuses_to_start_naming_it() {
        let error =
            parse("version = 1\n[deny]\ncompose_exceptions = [\"privileged\", \"priviledged\"]\n")
                .unwrap_err();
        assert!(
            matches!(&error, HostPolicyError::UnknownComposeCheck { name, .. } if name == "priviledged"),
            "{error}"
        );
        assert!(error.to_string().contains("`priviledged`"), "{error}");
        // A typo is reported even next to `all`, which would otherwise hide it.
        assert!(matches!(
            parse("version = 1\n[deny]\ncompose_exceptions = [\"all\", \"priviledged\"]\n"),
            Err(HostPolicyError::UnknownComposeCheck { .. })
        ));
    }

    #[test]
    fn a_newer_version_refuses_to_start() {
        let error = parse("version = 2\n").unwrap_err();
        assert!(
            matches!(
                error,
                HostPolicyError::UnsupportedVersion {
                    version: 2,
                    supported: SUPPORTED_VERSION,
                    ..
                }
            ),
            "{error}"
        );
        assert!(error.to_string().contains("version 2"), "{error}");
    }

    #[test]
    fn a_missing_or_malformed_version_refuses_to_start() {
        assert!(matches!(
            parse("[deny]\ncompose_exceptions = [\"privileged\"]\n"),
            Err(HostPolicyError::MissingVersion { .. })
        ));
        // An empty file is most often a write that failed half-way.
        assert!(matches!(
            parse(""),
            Err(HostPolicyError::MissingVersion { .. })
        ));
        for text in [
            "version = \"1\"\n",
            "version = 0\n",
            "version = -1\n",
            "version = 1.5\n",
        ] {
            assert!(
                matches!(parse(text), Err(HostPolicyError::InvalidValue { .. })),
                "{text:?}"
            );
        }
    }

    /// Mode bits on the file say nothing about who can swap it for another.
    #[cfg(unix)]
    #[test]
    fn a_file_in_a_directory_others_can_write_refuses_to_start() {
        let (dir, path) = write_policy(FULL, 0o600);
        set_mode(dir.path(), 0o777);
        for loaded in [
            HostPolicy::load_from(Some(&path), Path::new("/nonexistent")),
            HostPolicy::load_from(None, &path),
        ] {
            assert!(matches!(
                loaded,
                Err(HostPolicyError::ReplaceableByOthers { .. })
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_writable_by_group_or_others_refuses_to_start_naming_the_mode() {
        for (mode, shown) in [(0o664, "0664"), (0o646, "0646"), (0o666, "0666")] {
            let (_dir, path) = write_policy(FULL, mode);
            let error = HostPolicy::load_from(Some(&path), Path::new("/nonexistent")).unwrap_err();
            assert!(
                matches!(&error, HostPolicyError::WritableByOthers { mode: found, .. } if *found == mode),
                "mode {mode:o}: {error}"
            );
            assert!(error.to_string().contains(shown), "{error}");
        }
        // Readable by everyone is fine: the policy holds no secrets.
        for mode in [0o600, 0o640, 0o644, 0o444] {
            let (_dir, path) = write_policy(FULL, mode);
            assert!(
                HostPolicy::load_from(Some(&path), Path::new("/nonexistent")).is_ok(),
                "mode {mode:o}"
            );
        }
    }

    // --- Format ---

    /// The example in ADR-135 §3 is what operators copy.
    fn adr_example() -> &'static str {
        let adr = include_str!("../../../docs/adr/135-host-policy-file.md");
        let format = &adr[adr.find("### 3. Format").expect("ADR-135 has §3")..];
        let start = format.find("```toml\n").expect("§3 has a TOML example") + "```toml\n".len();
        &format[start..start + format[start..].find("```").unwrap()]
    }

    #[test]
    fn the_adr_format_example_loads_as_written() {
        let policy = parse(adr_example()).unwrap();
        assert!(policy.denies(crate::HostCapability::ContainerExec));
        assert!(policy.denies(crate::HostCapability::SelfUpdate));
        assert!(policy.compose_pins().pins(ComposeSecurityCheck::Privileged));
    }

    #[test]
    fn the_documented_example_loads_in_full() {
        let policy = parse(FULL).unwrap();
        assert_eq!(policy.denied_capabilities().count(), 0);
        for check in [
            ComposeSecurityCheck::Privileged,
            ComposeSecurityCheck::DockerSocket,
            ComposeSecurityCheck::Capabilities,
            ComposeSecurityCheck::Devices,
            ComposeSecurityCheck::HostNetwork,
            ComposeSecurityCheck::HostPid,
            ComposeSecurityCheck::HostIpc,
            ComposeSecurityCheck::BindMounts,
        ] {
            assert!(policy.compose_pins().pins(check), "{}", check.as_str());
        }
        assert!(!policy.compose_pins().pins(ComposeSecurityCheck::Extends));
    }

    /// A missing group is how a file cut short looks, so only an empty list
    /// that is written down denies nothing.
    #[test]
    fn a_missing_group_refuses_to_start_naming_the_key() {
        for (text, missing) in [
            ("version = 1\n", "[deny]"),
            ("version = 1\n[deny]\n", "deny.capabilities"),
            (
                "version = 1\n[deny]\ncapabilities = [\"container_exec\"]\n",
                "deny.compose_exceptions",
            ),
            (
                "version = 1\n[deny]\ncompose_exceptions = [\"all\"]\n",
                "deny.capabilities",
            ),
        ] {
            let error = parse(text).unwrap_err();
            assert!(
                matches!(&error, HostPolicyError::MissingKey { key, .. } if *key == missing),
                "{text:?}: {error}"
            );
            assert!(error.to_string().contains(missing), "{error}");
        }
    }

    /// The example operators copy, cut off anywhere: it refuses to start, or
    /// it denies exactly what the whole file does. Never less.
    #[test]
    fn no_truncation_of_the_documented_example_denies_less_than_it() {
        let example = adr_example();
        let whole = parse(example).unwrap();
        let mut refused = 0;
        for (end, _) in example.char_indices() {
            match parse(&example[..end]) {
                Ok(policy) => assert_eq!(
                    policy,
                    whole,
                    "cut after {end} bytes: {:?}",
                    &example[..end]
                ),
                Err(_) => refused += 1,
            }
        }
        assert!(refused > example.len() / 2, "{refused}");
    }

    #[test]
    fn an_empty_list_denies_nothing_in_that_group() {
        assert!(
            parse("version = 1\n[deny]\ncapabilities = []\ncompose_exceptions = []\n")
                .unwrap()
                .is_unrestricted()
        );
        let only_compose = parse(
            "version = 1\n[deny]\ncapabilities = []\ncompose_exceptions = [\"privileged\"]\n",
        )
        .unwrap();
        assert_eq!(only_compose.denied_capabilities().count(), 0);
        assert!(only_compose
            .compose_pins()
            .pins(ComposeSecurityCheck::Privileged));
    }

    #[test]
    fn all_pins_every_compose_check() {
        let policy =
            parse("version = 1\n[deny]\ncapabilities = []\ncompose_exceptions = [\"all\"]\n")
                .unwrap();
        assert_eq!(policy.compose_pins(), &ComposePins::All);
        assert!(policy.compose_pins().pins(ComposeSecurityCheck::PullPolicy));
    }

    #[test]
    fn a_list_of_the_wrong_type_refuses_to_start_naming_the_key() {
        for (text, key) in [
            (
                "version = 1\n[deny]\ncapabilities = \"sandboxes\"\n",
                "deny.capabilities",
            ),
            (
                "version = 1\n[deny]\ncapabilities = [1]\n",
                "deny.capabilities",
            ),
            (
                "version = 1\n[deny]\ncompose_exceptions = true\n",
                "deny.compose_exceptions",
            ),
            ("version = 1\ndeny = \"all\"\n", "deny"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(
                matches!(&error, HostPolicyError::InvalidValue { key: found, .. } if found == key),
                "{text:?}: {error}"
            );
        }
    }

    #[test]
    fn a_file_larger_than_the_limit_is_refused_without_being_parsed() {
        let padding = "#".repeat(MAX_HOST_POLICY_FILE_BYTES as usize);
        let (_dir, path) = write_policy(&format!("version = 1\n{padding}\n"), 0o600);
        assert!(matches!(
            HostPolicy::load_from(Some(&path), Path::new("/nonexistent")),
            Err(HostPolicyError::TooLarge { .. })
        ));
    }
}
