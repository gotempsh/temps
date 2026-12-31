// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pulling a managed image so that its tag means the pinned digest.

use std::future::Future;

use bollard::query_parameters::TagImageOptionsBuilder;
use bollard::Docker;
use temps_docker_util::{pull_image, DockerUtilError, PullSpec, PullTimeouts};
use tracing::{info, warn};

use crate::{find, ImageUse, PinnedImage};

/// What `reference` names on this host after [`pull`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullOutcome {
    /// Not an image Temps pins: whatever the registry serves for it.
    Unpinned,
    /// Exactly the digest this release pins.
    Pinned,
    /// A newer build of the same tag that was already on this host.
    KeptNewer,
}

/// Pull `reference`, at its pinned digest when it is a service image this
/// release pins. The tag of a helper ([`ready`]) is an ordinary image here: a
/// service that names it does so by the operator's choice.
///
/// The pinned digest is downloaded only when it is not on the host yet, so
/// this works without the registry afterwards. The tag is then pointed at it,
/// because containers of managed services are created from the tag.
///
/// One case keeps what the host has: a service image under this tag that was
/// built **after** the pinned one. The previous release followed the tag, so
/// a database here may already have run on that newer build, and an older
/// server can refuse its data files.
///
/// `timeouts.total` bounds everything asked of the daemon, not only the
/// download. Errors are the caller's to retry, or to answer with a local copy.
pub async fn pull(
    docker: &Docker,
    reference: &str,
    timeouts: Option<PullTimeouts>,
) -> Result<PullOutcome, DockerUtilError> {
    within(
        timeouts,
        reference,
        pull_to_tag(docker, reference, timeouts),
    )
    .await
}

async fn within<T>(
    timeouts: Option<PullTimeouts>,
    reference: &str,
    work: impl Future<Output = Result<T, DockerUtilError>>,
) -> Result<T, DockerUtilError> {
    let Some(PullTimeouts { total, .. }) = timeouts else {
        return work.await;
    };
    tokio::time::timeout(total, work).await.unwrap_or_else(|_| {
        Err(DockerUtilError::PullTimedOut {
            reference: reference.to_string(),
            total_secs: total.as_secs(),
        })
    })
}

async fn pull_to_tag(
    docker: &Docker,
    reference: &str,
    timeouts: Option<PullTimeouts>,
) -> Result<PullOutcome, DockerUtilError> {
    let spec = |reference| {
        let spec = PullSpec::new(reference);
        match timeouts {
            Some(timeouts) => spec.timeouts(timeouts),
            None => spec,
        }
    };
    let Some(pin) = find(reference).filter(|pin| pin.used_as == ImageUse::Service) else {
        return pull_image(docker, spec(reference))
            .await
            .map(|()| PullOutcome::Unpinned);
    };

    let pinned = match docker.inspect_image(pin.reference).await {
        Ok(image) => image,
        Err(_) => {
            pull_image(docker, spec(pin.reference)).await?;
            docker
                .inspect_image(pin.reference)
                .await
                .map_err(|source| failed(pin, source))?
        }
    };

    if let Ok(local) = docker.inspect_image(reference).await {
        if local.id.is_some() && local.id == pinned.id {
            return Ok(PullOutcome::Pinned);
        }
        if local.created > pinned.created {
            warn!(
                image = reference,
                pinned = pin.digest,
                "Keeping the newer build of this image that is already on the host: \
                 a database may have run on it, and an older build may not read its data"
            );
            return Ok(PullOutcome::KeptNewer);
        }
    }

    let (repository, tag) = split_tag(reference);
    docker
        .tag_image(
            pinned.id.as_deref().unwrap_or(pin.reference),
            Some(
                TagImageOptionsBuilder::new()
                    .repo(repository)
                    .tag(tag)
                    .build(),
            ),
        )
        .await
        .map_err(|source| failed(pin, source))?;
    info!(
        image = reference,
        pinned = pin.digest,
        "Image ready at the digest pinned by this release"
    );
    Ok(PullOutcome::Pinned)
}

/// The image to start a helper container from: the pinned digest, downloaded
/// unless it is on the host.
///
/// No tag is read or changed, so whatever the host calls by the same name is
/// neither run nor touched. The exception is a host that cannot download the
/// digest but has the tag from an earlier release: the task runs on that one,
/// with a warning, because a backup or a scan must not stop working on an
/// upgrade without a registry.
pub async fn ready(
    docker: &Docker,
    pin: &PinnedImage,
    timeouts: Option<PullTimeouts>,
) -> Result<&'static str, DockerUtilError> {
    let download = async {
        if docker.inspect_image(pin.reference).await.is_ok() {
            return Ok(());
        }
        let spec = PullSpec::new(pin.reference);
        let spec = match timeouts {
            Some(timeouts) => spec.timeouts(timeouts),
            None => spec,
        };
        pull_image(docker, spec).await
    };
    let error = match within(timeouts, pin.reference, download).await {
        Ok(()) => return Ok(pin.reference),
        Err(error) => error,
    };
    if let Some(tagged) = pin.tagged {
        if docker.inspect_image(tagged).await.is_ok() {
            warn!(
                image = tagged,
                pinned = pin.digest,
                error = %error.cause_text(),
                "Could not download the pinned build of this helper; using the copy \
                 an earlier release left on this host"
            );
            return Ok(tagged);
        }
    }
    Err(error)
}

fn failed(pin: &PinnedImage, source: bollard::errors::Error) -> DockerUtilError {
    DockerUtilError::PullFailed {
        reference: pin.reference.to_string(),
        source,
    }
}

/// `repo:tag` as Docker's tag call takes it. A colon before the last slash
/// belongs to a registry port.
fn split_tag(reference: &str) -> (&str, &str) {
    match reference.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => (repository, tag),
        _ => (reference, "latest"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BUSYBOX, POSTGRES_WALG_18};
    use serde_json::json;
    use temps_docker_capture::{FakeDocker, Method};

    const POSTGRES: &str = "gotempsh/postgres-walg:18-bookworm";

    fn image(id: &str, created: &str) -> serde_json::Value {
        json!({ "Id": id, "Created": created })
    }

    fn on_host(fake: &FakeDocker, reference: &str, id: &str, created: &str) {
        fake.respond(
            Method::GET,
            &format!("/images/{reference}/json"),
            200,
            image(id, created),
        );
    }

    /// `METHOD what` of every change the daemon was asked for.
    fn changes(fake: &FakeDocker) -> Vec<String> {
        fake.calls()
            .into_iter()
            .filter(|call| call.method == "POST")
            .map(|call| format!("{} {}", call.path, call.query))
            .collect()
    }

    fn only_pull(fake: &FakeDocker) -> String {
        let pulls: Vec<_> = changes(fake)
            .into_iter()
            .filter(|change| change.starts_with("/images/create"))
            .collect();
        assert_eq!(pulls.len(), 1, "{pulls:?}");
        pulls[0]
            .replace("%3A", ":")
            .replace("%40", "@")
            .replace("%2F", "/")
    }

    #[tokio::test]
    async fn a_service_tag_is_pulled_at_its_pinned_digest_and_named_by_the_tag() {
        let fake = FakeDocker::start().await.expect("fake Docker");
        let outcome = pull(&fake.docker(), POSTGRES, None).await.expect("pull");
        assert_eq!(outcome, PullOutcome::Pinned);
        assert!(
            only_pull(&fake).contains(POSTGRES_WALG_18.reference),
            "{}",
            only_pull(&fake)
        );
        assert!(
            fake.docker().inspect_image(POSTGRES).await.is_ok(),
            "containers are created from the tag, so it must exist"
        );
    }

    #[tokio::test]
    async fn an_image_already_at_the_pinned_digest_needs_no_registry() {
        let fake = FakeDocker::start().await.expect("fake Docker");
        for reference in [POSTGRES_WALG_18.reference, POSTGRES] {
            on_host(&fake, reference, "sha256:same", "2026-12-01T00:00:00Z");
        }
        assert_eq!(
            pull(&fake.docker(), POSTGRES, None).await.expect("pull"),
            PullOutcome::Pinned
        );
        assert_eq!(changes(&fake), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_moved_tag_is_pointed_back_at_the_pinned_digest() {
        let fake = FakeDocker::start().await.expect("fake Docker");
        on_host(
            &fake,
            POSTGRES_WALG_18.reference,
            "sha256:pinned",
            "2026-12-01T00:00:00Z",
        );
        on_host(&fake, POSTGRES, "sha256:older", "2026-11-01T00:00:00Z");
        assert_eq!(
            pull(&fake.docker(), POSTGRES, None).await.expect("pull"),
            PullOutcome::Pinned
        );
        assert_eq!(
            changes(&fake),
            ["/images/sha256:pinned/tag repo=gotempsh%2Fpostgres-walg&tag=18-bookworm"]
        );
    }

    #[tokio::test]
    async fn a_database_never_goes_back_to_an_older_build() {
        let fake = FakeDocker::start().await.expect("fake Docker");
        on_host(
            &fake,
            POSTGRES_WALG_18.reference,
            "sha256:pinned",
            "2026-11-01T00:00:00Z",
        );
        on_host(&fake, POSTGRES, "sha256:newer", "2026-12-01T00:00:00Z");
        assert_eq!(
            pull(&fake.docker(), POSTGRES, None).await.expect("pull"),
            PullOutcome::KeptNewer
        );
        assert_eq!(changes(&fake), Vec::<String>::new());
    }

    /// A daemon that stops answering outside the download itself must not hold
    /// the caller either.
    #[tokio::test]
    async fn a_daemon_that_never_answers_is_given_up_on() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port");
        let docker = Docker::connect_with_http(
            &format!("http://{}", silent.local_addr().expect("address")),
            120,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("client");
        let timeouts = PullTimeouts {
            idle: std::time::Duration::from_millis(50),
            total: std::time::Duration::from_millis(100),
        };
        let error = pull(&docker, POSTGRES, Some(timeouts))
            .await
            .expect_err("no answer");
        assert!(
            matches!(error, DockerUtilError::PullTimedOut { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_helper_runs_the_digest_even_when_its_tag_is_on_the_host() {
        let fake = FakeDocker::start().await.expect("fake Docker");
        on_host(
            &fake,
            "busybox:latest",
            "sha256:other",
            "2026-12-01T00:00:00Z",
        );
        assert_eq!(
            ready(&fake.docker(), &BUSYBOX, None).await.expect("ready"),
            BUSYBOX.reference
        );
        assert!(only_pull(&fake).contains(BUSYBOX.reference));
        assert_eq!(changes(&fake).len(), 1, "the tag is left alone");
        // On the host now: the next use needs no registry.
        ready(&fake.docker(), &BUSYBOX, None).await.expect("ready");
        assert_eq!(changes(&fake).len(), 1);
    }

    #[tokio::test]
    async fn without_a_registry_a_helper_uses_the_tag_the_host_has() {
        let fake = FakeDocker::start().await.expect("fake Docker");
        fake.respond(
            Method::POST,
            "/images/create",
            500,
            json!({ "message": "registry unreachable" }),
        );
        let error = ready(&fake.docker(), &BUSYBOX, None)
            .await
            .expect_err("nothing to run");
        assert!(error.to_string().contains(BUSYBOX.digest), "{error}");

        on_host(
            &fake,
            "busybox:latest",
            "sha256:other",
            "2026-11-01T00:00:00Z",
        );
        assert_eq!(
            ready(&fake.docker(), &BUSYBOX, None).await.expect("ready"),
            "busybox:latest"
        );
    }

    /// `postgres:18` is a helper of Temps and also a name an operator can give
    /// a service.
    #[tokio::test]
    async fn a_service_on_the_tag_of_a_helper_is_pulled_as_written() {
        let fake = FakeDocker::start().await.expect("fake Docker");
        assert_eq!(
            pull(&fake.docker(), "postgres:18", None)
                .await
                .expect("pull"),
            PullOutcome::Unpinned
        );
        assert!(!only_pull(&fake).contains("sha256"));
        assert_eq!(changes(&fake).len(), 1, "nothing is tagged");
    }

    #[tokio::test]
    async fn an_image_the_operator_chose_follows_its_own_tag() {
        let fake = FakeDocker::start().await.expect("fake Docker");
        let chosen = "registry.example.com/team/postgres:18";
        assert_eq!(
            pull(&fake.docker(), chosen, None).await.expect("pull"),
            PullOutcome::Unpinned
        );
        assert!(only_pull(&fake).contains(chosen));
        assert_eq!(changes(&fake).len(), 1, "nothing is tagged");
    }

    #[tokio::test]
    async fn a_failed_pull_leaves_the_tag_alone_and_names_the_digest() {
        let fake = FakeDocker::start().await.expect("fake Docker");
        on_host(&fake, POSTGRES, "sha256:older", "2026-11-01T00:00:00Z");
        fake.respond(
            Method::POST,
            "/images/create",
            500,
            json!({ "message": "registry unreachable" }),
        );
        let error = pull(&fake.docker(), POSTGRES, None)
            .await
            .expect_err("the registry is down");
        assert!(
            error.to_string().contains(POSTGRES_WALG_18.digest),
            "{error}"
        );
        assert_eq!(changes(&fake).len(), 1, "no tag call");
    }

    /// Against a real daemon: it finds the digest it pulled and starts a
    /// container from it. No tag of the host is read or written.
    #[tokio::test]
    async fn a_real_daemon_has_the_digest_that_was_made_ready() {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker client unavailable, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker daemon not responding, skipping");
            return;
        }
        let image = match ready(&docker, &crate::ALPINE, None).await {
            Ok(image) => image,
            Err(error) => {
                println!("Registry unavailable, skipping: {error}");
                return;
            }
        };
        if image != crate::ALPINE.reference {
            println!("Registry unavailable, skipping");
            return;
        }
        let pinned = docker.inspect_image(image).await.expect("the digest");
        assert!(pinned
            .repo_digests
            .unwrap_or_default()
            .iter()
            .any(|digest| digest.ends_with(crate::ALPINE.digest)));
    }
}
