// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which of the configured Docker registry credentials a build is handed.
//!
//! The registry configured in settings is instance-wide, but a build gets its
//! credentials only for the registries its own Dockerfile pulls an image from
//! (`FROM`, `COPY --from`, `RUN --mount=from=`, the `# syntax=` frontend). A
//! build that pulls nothing from the registry is sent no credentials at all.
//! The credentials travel to the daemon as registry auth for its pulls, never
//! as a build argument, so no `RUN` step and no image layer can read them,
//! and the build log names only the registry hosts.

use super::*;

/// Largest Dockerfile read to find the registries a build pulls from. A
/// larger one gets no credentials instead of being read whole.
pub(super) const MAX_DOCKERFILE_BYTES: u64 = 5 * 1024 * 1024;

/// The configured credentials a build of `dockerfile` is handed, and the
/// build-log lines that say so. Lines name registry hosts only.
pub(super) struct ScopedRegistryCredentials {
    pub(super) credentials: temps_deployer::BuildRegistryCredentials,
    pub(super) notes: Vec<(LogLevel, String)>,
}

/// The credentials among `configured` for the registries `dockerfile`, built
/// with `build_args` (as Docker receives them), pulls from.
pub(super) fn scope_registry_credentials(
    configured: &temps_deployer::BuildRegistryCredentials,
    dockerfile: &str,
    build_args: &HashMap<String, String>,
) -> ScopedRegistryCredentials {
    let pulled = temps_deployer::build_protocol::dockerfile_pulled_images(dockerfile, build_args);
    let credentials = configured.scoped_to(&pulled);
    let mut notes = Vec::new();
    if pulled.over_limit {
        notes.push((
            LogLevel::Warning,
            format!(
                "The Dockerfile's ARG values expand to more than Temps follows to find the \
                 registries it pulls from, so the configured credentials for {} are not sent: \
                 its images are pulled anonymously.",
                configured.registries().collect::<Vec<_>>().join(", ")
            ),
        ));
    }
    if !credentials.is_empty() {
        notes.push((
            LogLevel::Info,
            format!(
                "Pulling images from {} with the configured registry credentials",
                credentials.registries().collect::<Vec<_>>().join(", ")
            ),
        ));
    }
    let withheld: Vec<&str> = configured
        .registries()
        .filter(|registry| !credentials.registries().any(|sent| sent == *registry))
        .collect();
    if pulled.unresolved > 0 && !withheld.is_empty() {
        notes.push((
            LogLevel::Warning,
            format!(
                "{} image reference(s) in the Dockerfile name a registry that is not known \
                 before the build (it depends on a platform argument or an ENV, or the reference \
                 cannot be read), so the configured credentials for {} are not sent for them: \
                 an image from that registry is pulled anonymously and fails if it is private. \
                 Write the registry host literally, or through a global ARG, to pull it with \
                 the credentials.",
                pulled.unresolved,
                withheld.join(", ")
            ),
        ));
    }
    ScopedRegistryCredentials { credentials, notes }
}

/// `path`'s contents when it is UTF-8 and at most `MAX_DOCKERFILE_BYTES`.
pub(super) fn read_dockerfile(path: &Path) -> Result<Option<String>, std::io::Error> {
    let mut contents = String::new();
    fs::File::open(path)?
        .take(MAX_DOCKERFILE_BYTES + 1)
        .read_to_string(&mut contents)?;
    Ok((contents.len() as u64 <= MAX_DOCKERFILE_BYTES).then_some(contents))
}

/// The values Docker expands the Dockerfile with: both maps, an empty value
/// dropped (see `docker_build_args`).
pub(super) fn dockerfile_args(
    build_args: &HashMap<String, String>,
    buildkit_args: &HashMap<String, String>,
) -> HashMap<String, String> {
    build_args
        .iter()
        .chain(buildkit_args)
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

impl BuildImageJob {
    /// The configured registry credentials this build is handed (see
    /// [`scope_registry_credentials`]), with what it says in the build log.
    /// A Dockerfile that cannot be read gets none: the build pulls
    /// anonymously, as it would with no registry configured.
    pub(super) async fn registry_credentials_for_build(
        &self,
        context: &WorkflowContext,
        dockerfile_path: &Path,
        build_args: &HashMap<String, String>,
        buildkit_args: &HashMap<String, String>,
    ) -> Result<temps_deployer::BuildRegistryCredentials, WorkflowError> {
        let configured = &self.build_config.registry_credentials;
        // Like build secrets, credentials never leave the control plane: a
        // worker or CI build gets none (and is warned about it elsewhere).
        let off_control_plane = self.remote_builder_node_id.is_some() || self.external_build;
        if configured.is_empty() || off_control_plane {
            return Ok(Default::default());
        }
        let contents = match read_dockerfile(dockerfile_path) {
            Ok(Some(contents)) => contents,
            outcome => {
                let reason = match outcome {
                    Err(error) => format!("could not be read ({error})"),
                    _ => format!("is larger than {MAX_DOCKERFILE_BYTES} bytes"),
                };
                self.log_with_level(
                    context,
                    LogLevel::Warning,
                    format!(
                        "The Dockerfile {reason}, so the registries it pulls from are unknown and \
                         the configured registry credentials are not sent: its images are pulled \
                         anonymously."
                    ),
                )
                .await?;
                return Ok(Default::default());
            }
        };
        let args = dockerfile_args(build_args, buildkit_args);
        let scoped = scope_registry_credentials(configured, &contents, &args);
        for (level, note) in scoped.notes {
            self.log_with_level(context, level, note).await?;
        }
        Ok(scoped.credentials)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured() -> temps_deployer::BuildRegistryCredentials {
        temps_deployer::BuildRegistryCredentials::for_registry(
            "https://registry.example.com",
            temps_deployer::remote::RemotePullCredentials {
                username: Some("builder".to_string()),
                password: Some("registry-pw-5be1".to_string()),
                identity_token: None,
                server_address: None,
            },
        )
        .expect("names a registry")
    }

    fn notes(scoped: &ScopedRegistryCredentials) -> String {
        scoped
            .notes
            .iter()
            .map(|(_, note)| note.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_dockerfile_that_pulls_from_the_registry_gets_its_credentials_and_says_so() {
        let scoped = scope_registry_credentials(
            &configured(),
            "ARG BASE=registry.example.com/team/base:1\nFROM ${BASE}\n",
            &HashMap::new(),
        );
        assert_eq!(
            scoped.credentials.registries().collect::<Vec<_>>(),
            ["registry.example.com"]
        );
        let notes = notes(&scoped);
        assert!(
            notes.contains(
                "Pulling images from registry.example.com with the configured registry credentials"
            ),
            "{notes}"
        );
        assert!(!notes.contains("registry-pw-5be1"), "{notes}");
        assert!(!notes.contains("builder"), "{notes}");
    }

    /// A build argument decides the base image, so it decides whether the
    /// build gets the credentials.
    #[test]
    fn a_build_argument_that_moves_the_base_elsewhere_takes_the_credentials_away() {
        let dockerfile = "ARG BASE=registry.example.com/team/base:1\nFROM ${BASE}\n";
        let args = HashMap::from([("BASE".to_string(), "node:22".to_string())]);
        let scoped = scope_registry_credentials(&configured(), dockerfile, &args);
        assert!(scoped.credentials.is_empty());
        assert!(scoped.notes.is_empty(), "{}", notes(&scoped));
    }

    #[test]
    fn a_dockerfile_that_pulls_only_public_images_gets_nothing_and_says_nothing() {
        let scoped = scope_registry_credentials(
            &configured(),
            "FROM node:22\nRUN npm ci\n",
            &HashMap::new(),
        );
        assert!(scoped.credentials.is_empty());
        assert!(scoped.notes.is_empty(), "{}", notes(&scoped));
    }

    /// An image whose registry is not known before the build gets no
    /// credentials, and the build log says why and how to fix it.
    #[test]
    fn an_unknown_registry_is_warned_about_without_the_credentials() {
        let scoped = scope_registry_credentials(
            &configured(),
            "FROM node:22\nENV TOOLS=registry.example.com/tools\nCOPY --from=$TOOLS /a /b\n",
            &HashMap::new(),
        );
        assert!(scoped.credentials.is_empty());
        let [(LogLevel::Warning, warning)] = scoped.notes.as_slice() else {
            panic!("one warning: {}", notes(&scoped));
        };
        assert!(
            warning.contains("credentials for registry.example.com are not sent"),
            "{warning}"
        );
        assert!(!warning.contains("registry-pw-5be1"), "{warning}");
    }

    /// A Dockerfile whose `ARG`s grow without bound gets no credentials, even
    /// though it pulls from the registry, and the build log says why.
    #[test]
    fn args_that_expand_past_the_limit_get_no_credentials_and_a_warning() {
        let dockerfile = format!(
            "FROM registry.example.com/base\nARG A=x\n{}",
            "ARG A=$A$A\n".repeat(40)
        );
        let scoped = scope_registry_credentials(&configured(), &dockerfile, &HashMap::new());
        assert!(scoped.credentials.is_empty());
        let [(LogLevel::Warning, warning)] = scoped.notes.as_slice() else {
            panic!("one warning: {}", notes(&scoped));
        };
        assert!(
            warning.contains("credentials for registry.example.com are not sent"),
            "{warning}"
        );
        assert!(!warning.contains("registry-pw-5be1"), "{warning}");
    }

    #[test]
    fn a_dockerfile_over_the_limit_is_not_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let small = dir.path().join("Dockerfile");
        std::fs::write(&small, "FROM node:22\n").expect("write");
        assert_eq!(
            read_dockerfile(&small).expect("readable").as_deref(),
            Some("FROM node:22\n")
        );
        let large = dir.path().join("Large.Dockerfile");
        let file = std::fs::File::create(&large).expect("create");
        file.set_len(MAX_DOCKERFILE_BYTES + 1).expect("grow");
        assert_eq!(read_dockerfile(&large).expect("readable"), None);
    }
}
