// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One question a plugin can answer: may a workload come from here?
//!
//! Core has no rule of its own about where workloads come from. It asks a
//! [`WorkloadSourceGate`] when something is requested (so the person asking is
//! refused at once), and again right before the source is used, because a
//! deployment can wait for hours in between. Without a gate nothing is asked,
//! nothing is parsed and nothing is refused.
//!
//! The gate judges names, before anything is downloaded or built. A plugin
//! that needs the image itself has to look at it on the host that runs it.

use std::fmt;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use thiserror::Error;

use crate::deployment::GateDecision;
use crate::problemdetails::{self, Problem};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How long a gate may take. It judges names, and callers hold locks while
/// they wait: a gate that hangs must not stop an environment's deployments.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// What an image named in a request is for.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImageRole {
    /// The application a deployment runs.
    Application,
    /// A service of a Compose stack.
    ComposeService { service: String },
    /// A managed service whose creator chose the image. The default image of
    /// a managed service is not asked about.
    ManagedService { service_type: String },
    /// A sandbox whose creator chose the image.
    Sandbox,
}

/// Where a workload comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkloadSource {
    /// An image to be taken from a registry. `reference` is the text Docker
    /// will be given.
    Image { reference: String, role: ImageRole },
    /// An image sent to this server as an archive.
    ImageUpload,
    /// An image built from source code, wherever the build runs.
    SourceBuild,
    /// Source code in a git repository.
    Git,
    /// Something brings images that could not be listed. A gate with any rule
    /// about images has to refuse this; one without has nothing to say. What
    /// else it may bring is named beside it.
    Unlisted { reason: String },
    /// A sandbox filled from a snapshot taken on this server. Nothing records
    /// which image that started from, so a gate with any rule about images
    /// has to refuse this unless whoever sets the rule accepts snapshots.
    SandboxSnapshot,
    /// An image a build starts from or copies files out of: `FROM`,
    /// `COPY --from`, `RUN --mount=from=` and the Dockerfile's own frontend.
    BaseImage { reference: String },
    /// A build whose base images could not all be told from its Dockerfile. A
    /// gate with any rule about base images has to refuse this.
    UnlistedBaseImages { reason: String },
}

/// An image nobody named: an image source found it by scanning a registry for
/// what the reference it follows points to now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedImage {
    /// The image as Docker will be given it, with the digest the scan found.
    pub reference: String,
    /// What the source follows, with the tag the scan selected:
    /// `registry/repository:tag`.
    pub follows: String,
}

/// Who is asking, as far as it is known. A rule of the whole server applies
/// with neither.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkloadSourceScope {
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
}

/// Decides whether workloads may come from the given sources.
///
/// A plugin registers an `Arc<dyn WorkloadSourceGate>` in the service
/// registry; core picks it up once every plugin has registered. There is one
/// gate, and a plugin with several rules combines them.
#[async_trait]
pub trait WorkloadSourceGate: Send + Sync {
    /// [`GateDecision::Block`] refuses all of `sources`; its reason is shown to
    /// the person asking and says what to do about it. An error refuses too:
    /// not knowing the rules is not permission.
    async fn check(
        &self,
        scope: WorkloadSourceScope,
        sources: &[WorkloadSource],
    ) -> Result<GateDecision, BoxError>;

    /// May an image run that a scan chose, and not a person? Asked after
    /// [`Self::check`] accepted the image itself, for the deployment the scan
    /// asks for and for every rollback or promotion of it. An image a person
    /// named is never asked about here. A gate that does not care who chose an
    /// image leaves this as it is.
    async fn check_followed_image(
        &self,
        _scope: WorkloadSourceScope,
        _image: &FollowedImage,
    ) -> Result<GateDecision, BoxError> {
        Ok(GateDecision::Allow)
    }
}

/// A decision that needs nothing but the question.
#[async_trait]
impl<F> WorkloadSourceGate for F
where
    F: Fn(WorkloadSourceScope, &[WorkloadSource]) -> GateDecision + Send + Sync,
{
    async fn check(
        &self,
        scope: WorkloadSourceScope,
        sources: &[WorkloadSource],
    ) -> Result<GateDecision, BoxError> {
        Ok(self(scope, sources))
    }
}

/// Why a workload may not come from where it was asked to.
#[derive(Debug, Error)]
pub enum WorkloadSourceError {
    /// The gate's own words.
    #[error("{reason}")]
    Refused { reason: String },
    /// The cause is for the log and not for the person asking.
    #[error(
        "Where this workload comes from could not be checked, so it was not accepted. Try again; \
         if it keeps failing, the server log has the cause"
    )]
    CheckFailed {
        #[source]
        source: BoxError,
    },
}

impl From<&WorkloadSourceError> for Problem {
    fn from(error: &WorkloadSourceError) -> Self {
        match error {
            WorkloadSourceError::Refused { .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_title("Workload Source Not Accepted")
                    .with_detail(error.to_string())
            }
            WorkloadSourceError::CheckFailed { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Workload Source Not Checked")
                    .with_detail(error.to_string())
            }
        }
    }
}

impl From<WorkloadSourceError> for Problem {
    fn from(error: WorkloadSourceError) -> Self {
        Self::from(&error)
    }
}

/// What core's services hold: the gate, once there is one.
///
/// Created before any plugin and cloned into the services that accept
/// workloads. All clones see the gate as soon as it is set.
#[derive(Clone, Default)]
pub struct WorkloadSources {
    gate: Arc<OnceLock<Arc<dyn WorkloadSourceGate>>>,
}

impl WorkloadSources {
    /// Sources judged by `gate`.
    pub fn gated_by(gate: Arc<dyn WorkloadSourceGate>) -> Self {
        let sources = Self::default();
        sources.set_gate(gate);
        sources
    }

    /// Returns `false` when a gate was set before, which then stays.
    pub fn set_gate(&self, gate: Arc<dyn WorkloadSourceGate>) -> bool {
        self.gate.set(gate).is_ok()
    }

    /// Whether anything will be asked. Lets a caller skip the work of listing
    /// what it would ask about.
    pub fn has_gate(&self) -> bool {
        self.gate.get().is_some()
    }

    /// [`Self::check`] for rules that hold for the whole server, asked before
    /// a project is known.
    pub async fn check_for_server(
        &self,
        sources: &[WorkloadSource],
    ) -> Result<(), WorkloadSourceError> {
        self.check(WorkloadSourceScope::default(), sources).await
    }

    /// May a workload come from all of `sources`?
    pub async fn check(
        &self,
        scope: WorkloadSourceScope,
        sources: &[WorkloadSource],
    ) -> Result<(), WorkloadSourceError> {
        self.check_hiding(scope, sources, str::to_string).await
    }

    /// [`Self::check`] for sources whose names can hold a secret. A gate that
    /// fails may repeat them, so `hide` gets its error before the log does.
    pub async fn check_hiding(
        &self,
        scope: WorkloadSourceScope,
        sources: &[WorkloadSource],
        hide: impl Fn(&str) -> String,
    ) -> Result<(), WorkloadSourceError> {
        let Some(gate) = self.gate.get().filter(|_| !sources.is_empty()) else {
            return Ok(());
        };
        Self::answer(scope, gate.check(scope, sources), hide).await
    }

    /// May `image`, which a scan chose, run? [`Self::check`] is asked about
    /// the image itself first.
    pub async fn check_followed_image(
        &self,
        scope: WorkloadSourceScope,
        image: &FollowedImage,
    ) -> Result<(), WorkloadSourceError> {
        let Some(gate) = self.gate.get() else {
            return Ok(());
        };
        Self::answer(
            scope,
            gate.check_followed_image(scope, image),
            str::to_string,
        )
        .await
    }

    async fn answer(
        scope: WorkloadSourceScope,
        question: impl Future<Output = Result<GateDecision, BoxError>>,
        hide: impl Fn(&str) -> String,
    ) -> Result<(), WorkloadSourceError> {
        let answer = tokio::time::timeout(CHECK_TIMEOUT, question)
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "there was no answer within {} seconds",
                    CHECK_TIMEOUT.as_secs()
                )
                .into())
            });
        match answer {
            Ok(GateDecision::Allow) => Ok(()),
            Ok(GateDecision::Block { reason }) => Err(WorkloadSourceError::Refused { reason }),
            Err(source) => {
                tracing::error!(
                    project_id = scope.project_id,
                    environment_id = scope.environment_id,
                    error = %hide(&source.to_string()),
                    "Workload sources could not be checked; refusing them"
                );
                Err(WorkloadSourceError::CheckFailed { source })
            }
        }
    }
}

impl fmt::Debug for WorkloadSources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkloadSources")
            .field("has_gate", &self.has_gate())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoUploads;

    #[async_trait]
    impl WorkloadSourceGate for NoUploads {
        async fn check(
            &self,
            scope: WorkloadSourceScope,
            sources: &[WorkloadSource],
        ) -> Result<GateDecision, BoxError> {
            if scope.environment_id == Some(13) {
                return Err("the rules could not be read from db.internal".into());
            }
            Ok(if sources.contains(&WorkloadSource::ImageUpload) {
                GateDecision::Block {
                    reason: "Uploads are off".to_string(),
                }
            } else {
                GateDecision::Allow
            })
        }
    }

    #[tokio::test]
    async fn without_a_gate_nothing_is_refused() {
        let sources = WorkloadSources::default();
        assert!(!sources.has_gate());
        sources
            .check_for_server(&[WorkloadSource::ImageUpload])
            .await
            .expect("no rule");
    }

    /// Services are built before a plugin has registered its gate.
    #[tokio::test]
    async fn a_gate_set_later_is_seen_by_every_clone() {
        let sources = WorkloadSources::default();
        let held_by_a_service = sources.clone();
        assert!(sources.set_gate(Arc::new(NoUploads)));
        assert!(!sources.set_gate(Arc::new(NoUploads)), "one gate");
        let refused = held_by_a_service
            .check(
                WorkloadSourceScope::default(),
                &[WorkloadSource::Git, WorkloadSource::ImageUpload],
            )
            .await
            .expect_err("uploads are off");
        assert_eq!(refused.to_string(), "Uploads are off");
        assert_eq!(
            Problem::from(refused).status_code,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        held_by_a_service
            .check(WorkloadSourceScope::default(), &[WorkloadSource::Git])
            .await
            .expect("git is on");
    }

    #[tokio::test]
    async fn a_failing_gate_refuses_without_telling_why() {
        let refused = WorkloadSources::gated_by(Arc::new(NoUploads))
            .check(
                WorkloadSourceScope {
                    project_id: Some(1),
                    environment_id: Some(13),
                },
                &[WorkloadSource::Git],
            )
            .await
            .expect_err("a broken gate");
        assert!(matches!(refused, WorkloadSourceError::CheckFailed { .. }));
        assert!(!refused.to_string().contains("db.internal"), "{refused}");
        assert_eq!(
            Problem::from(refused).status_code,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// A gate that says nothing about who chose an image accepts what a scan
    /// chose; one that does is asked with what the source follows.
    #[tokio::test]
    async fn a_gate_may_care_that_a_scan_chose_the_image() {
        struct NoScans;

        #[async_trait]
        impl WorkloadSourceGate for NoScans {
            async fn check(
                &self,
                _: WorkloadSourceScope,
                _: &[WorkloadSource],
            ) -> Result<GateDecision, BoxError> {
                Ok(GateDecision::Allow)
            }

            async fn check_followed_image(
                &self,
                scope: WorkloadSourceScope,
                image: &FollowedImage,
            ) -> Result<GateDecision, BoxError> {
                Ok(GateDecision::Block {
                    reason: format!("{:?} follows {}", scope.environment_id, image.follows),
                })
            }
        }

        let scope = WorkloadSourceScope {
            project_id: Some(1),
            environment_id: Some(2),
        };
        let image = FollowedImage {
            reference: "registry.example.com/app@sha256:0".to_string(),
            follows: "registry.example.com/app:main".to_string(),
        };
        for sources in [
            WorkloadSources::default(),
            WorkloadSources::gated_by(Arc::new(NoUploads)),
        ] {
            sources
                .check_followed_image(scope, &image)
                .await
                .expect("no rule about scans");
        }
        let refused = WorkloadSources::gated_by(Arc::new(NoScans))
            .check_followed_image(scope, &image)
            .await
            .expect_err("scans are refused");
        assert_eq!(
            refused.to_string(),
            "Some(2) follows registry.example.com/app:main"
        );
    }

    /// A gate that never answers would keep every lock its caller holds.
    #[tokio::test(start_paused = true)]
    async fn a_gate_that_does_not_answer_refuses() {
        struct Hangs;

        #[async_trait]
        impl WorkloadSourceGate for Hangs {
            async fn check(
                &self,
                _: WorkloadSourceScope,
                _: &[WorkloadSource],
            ) -> Result<GateDecision, BoxError> {
                std::future::pending().await
            }
        }

        let outcome = WorkloadSources::gated_by(Arc::new(Hangs))
            .check_for_server(&[WorkloadSource::Git])
            .await;
        assert!(
            matches!(&outcome, Err(WorkloadSourceError::CheckFailed { source })
                if source.to_string().contains("30 seconds")),
            "{outcome:?}"
        );
    }
}
