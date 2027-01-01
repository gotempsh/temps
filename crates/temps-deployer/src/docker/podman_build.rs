// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a build needs beyond Docker's `/build` call when Podman runs it.
//!
//! Podman builds with Buildah, which has neither BuildKit's sessions nor its
//! cache namespaces:
//!
//! - **Secrets** for `RUN --mount=type=secret` travel as files in the build
//!   context, named by Podman's own `secrets` parameter. Podman moves them out
//!   of the context before the build starts, so no `COPY` can reach them, and
//!   deletes them when it ends. An engine that does not know the parameter
//!   would leave them in the context, so nothing is sent to an older Podman.
//! - **Cache mounts** carry the build's namespace in their IDs, which are
//!   written into the Dockerfile that Podman is sent.

use super::secret_mounts::MAX_BUILD_SECRET_BYTES;
use crate::build_protocol::CACHE_MOUNT_NAMESPACE_ARG;
use crate::{BuildRequest, BuilderError};
use bollard::Docker;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The first Podman whose Buildah (1.44) serves a secret as an environment
/// variable, which is how generated Dockerfiles read them.
const MIN_SECRETS_MAJOR: u32 = 6;

/// Largest Dockerfile whose cache mounts are rewritten.
const MAX_DOCKERFILE_BYTES: u64 = 1024 * 1024;

/// A file added to the build context, or replacing one in it.
pub(super) struct ContextFile {
    pub(super) path: PathBuf,
    pub(super) contents: Vec<u8>,
    pub(super) mode: u32,
}

/// The additions to one build. Not `Debug`: it holds secret values.
#[derive(Default)]
pub(super) struct PodmanBuild {
    pub(super) files: Vec<ContextFile>,
    /// The `secrets` parameter, URL-encoded: the ID and file of each secret.
    secrets: Option<String>,
}

impl PodmanBuild {
    /// What `request` needs on a Podman of version `major`.
    pub(super) fn new(request: &BuildRequest, major: u32) -> Result<Self, BuilderError> {
        let mut build = Self::default();
        build.files.extend(namespaced_dockerfile(request)?);
        if request.build_secrets.is_empty() {
            return Ok(build);
        }
        if major < MIN_SECRETS_MAJOR {
            return Err(BuilderError::Other(format!(
                "Cannot build image '{}': its Dockerfile uses RUN --mount=type=secret, which Temps \
                 supports on Podman {MIN_SECRETS_MAJOR}.0 or later, and this server runs Podman \
                 {major}. Update Podman, run Temps with Docker Engine, or deploy an image built \
                 elsewhere.",
                request.image_name
            )));
        }
        let prefix = format!(".temps-build-secret-{}", uuid::Uuid::new_v4().simple());
        let mut parameter = Vec::new();
        for (index, (id, value)) in request.build_secrets.iter().enumerate() {
            // Podman splits each entry on these.
            if id.contains([',', '=']) {
                return Err(BuilderError::Other(format!(
                    "Build secret '{id}' cannot be passed to Podman: its name has a ',' or '='."
                )));
            }
            if value.len() > MAX_BUILD_SECRET_BYTES {
                return Err(BuilderError::Other(format!(
                    "Build secret '{id}' is {} bytes, more than the {MAX_BUILD_SECRET_BYTES} bytes \
                     secret mounts accept.",
                    value.len()
                )));
            }
            let name = format!("{prefix}-{index}");
            parameter.push(format!("id={id},src={name}"));
            build.files.push(ContextFile {
                path: name.into(),
                contents: value.clone().into_bytes(),
                mode: 0o600,
            });
        }
        let parameter = serde_json::json!(parameter).to_string();
        build.secrets = Some(urlencoding::encode(&parameter).into_owned());
        Ok(build)
    }

    /// A client whose `/build` requests name the secrets, which bollard has no
    /// option for. A request it cannot add them to is not sent to `/build` at
    /// all: without the parameter the files would stay in the context.
    pub(super) fn client(&self, docker: &Docker) -> Docker {
        let docker = docker.clone();
        let Some(secrets) = self.secrets.clone() else {
            return docker;
        };
        docker.with_request_modifier(move |mut request| {
            if request.uri().path().ends_with("/build") {
                *request.uri_mut() = with_secrets(request.uri(), &secrets).unwrap_or_default();
            }
            request
        })
    }
}

fn with_secrets(uri: &http::Uri, secrets: &str) -> Option<http::Uri> {
    let mut parts = uri.clone().into_parts();
    let query = uri.query().unwrap_or_default();
    parts.path_and_query = Some(
        format!("{}?{query}&secrets={secrets}", uri.path())
            .parse()
            .ok()?,
    );
    http::Uri::from_parts(parts).ok()
}

/// The request's Dockerfile with its cache namespace in every cache mount, or
/// `None` when that changes nothing.
fn namespaced_dockerfile(request: &BuildRequest) -> Result<Option<ContextFile>, BuilderError> {
    let Some(namespace) = [&request.build_args, &request.build_args_buildkit]
        .into_iter()
        .find_map(|args| args.get(CACHE_MOUNT_NAMESPACE_ARG))
        .filter(|namespace| !namespace.is_empty())
    else {
        return Ok(None);
    };
    let dockerfile = request
        .dockerfile_path
        .clone()
        .unwrap_or_else(|| request.context_path.join("Dockerfile"));
    // The file itself, where the name is a link to another one in the context.
    // One outside it is not sent, and Podman reports it missing.
    let (Ok(root), Ok(file)) = (
        request.context_path.canonicalize(),
        dockerfile.canonicalize(),
    ) else {
        return Ok(None);
    };
    let Ok(path) = file.strip_prefix(&root).map(Path::to_path_buf) else {
        return Ok(None);
    };
    let mut contents = Vec::new();
    std::fs::File::open(&file)
        .and_then(|file| {
            file.take(MAX_DOCKERFILE_BYTES + 1)
                .read_to_end(&mut contents)
        })
        .map_err(BuilderError::IoError)?;
    if contents.len() as u64 > MAX_DOCKERFILE_BYTES {
        return Err(BuilderError::InvalidContext(format!(
            "The Dockerfile '{}' is larger than {} KiB.",
            path.display(),
            MAX_DOCKERFILE_BYTES / 1024
        )));
    }
    let content = String::from_utf8(contents).map_err(|_| {
        BuilderError::InvalidContext(format!(
            "The Dockerfile '{}' is not valid UTF-8.",
            path.display()
        ))
    })?;
    let namespaced = temps_presets::namespace_cache_mounts(&content, namespace);
    Ok((namespaced != content).then(|| ContextFile {
        path,
        contents: namespaced.into_bytes(),
        mode: 0o644,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(context: &Path, dockerfile: &str) -> BuildRequest {
        std::fs::write(context.join("Dockerfile"), dockerfile).unwrap();
        BuildRequest {
            pull_base_images: false,
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: Default::default(),
            cache_from: Vec::new(),
            image_name: "app:1".to_string(),
            context_path: context.to_path_buf(),
            dockerfile_path: None,
            build_args: [(CACHE_MOUNT_NAMESPACE_ARG.to_string(), "ns".to_string())].into(),
            build_args_buildkit: Default::default(),
            platform: None,
            log_path: context.join("build.log"),
        }
    }

    const CACHED: &str = "FROM scratch\nRUN --mount=type=cache,id=npm,target=/c x\n";

    #[test]
    fn the_dockerfile_it_is_sent_has_the_cache_namespace() {
        let context = tempfile::tempdir().unwrap();
        let mut request = request(context.path(), CACHED);
        let build = PodmanBuild::new(&request, 5).unwrap();
        assert_eq!(build.files.len(), 1);
        assert_eq!(build.files[0].path, Path::new("Dockerfile"));
        let sent = String::from_utf8_lossy(&build.files[0].contents);
        assert!(sent.contains("target=/c,id=ns-npm x"), "{sent}");

        // The file a link names, which is the one that is read.
        std::fs::create_dir(context.path().join("docker")).unwrap();
        std::fs::write(context.path().join("docker/app"), CACHED).unwrap();
        std::os::unix::fs::symlink("docker/app", context.path().join("Linked")).unwrap();
        request.dockerfile_path = Some(context.path().join("Linked"));
        let build = PodmanBuild::new(&request, 5).unwrap();
        assert_eq!(build.files[0].path, Path::new("docker/app"));

        // Nothing to change: no cache mount, or no namespace.
        request.dockerfile_path = None;
        request.build_args.clear();
        assert!(PodmanBuild::new(&request, 5).unwrap().files.is_empty());
    }

    #[test]
    fn a_secret_podman_cannot_take_is_refused_without_its_value() {
        let context = tempfile::tempdir().unwrap();
        let mut request = request(context.path(), "FROM scratch\n");
        for (id, value, reason) in [
            ("A,src=/etc/passwd", "hidden".to_string(), "','"),
            ("A", "hidden".repeat(MAX_BUILD_SECRET_BYTES), "more than"),
        ] {
            request.build_secrets = crate::BuildSecrets::new([(id.to_string(), value)].into());
            let Err(error) = PodmanBuild::new(&request, MIN_SECRETS_MAJOR) else {
                panic!("{id} was accepted");
            };
            let error = error.to_string();
            assert!(error.contains(reason), "{error}");
            assert!(!error.contains("hidden"), "{error}");
        }
    }

    #[test]
    fn the_secrets_parameter_is_added_to_the_query() {
        let uri = "http://engine/v1.41/build?t=app%3A1".parse().unwrap();
        assert_eq!(
            with_secrets(&uri, "%5B%5D").unwrap().to_string(),
            "http://engine/v1.41/build?t=app%3A1&secrets=%5B%5D"
        );
        // What is sent instead fails, and names no build endpoint.
        assert!(with_secrets(&uri, "not a query").is_none());
        assert_eq!(http::Uri::default().path(), "/");
    }
}
