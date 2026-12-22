// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What is asked about an image right before a container is created from it:
//! the server's own policy ([`ImagePolicyCheck`]), then the optional
//! [`ImageAdmission`], on the host that is about to run it. Shared by
//! application replicas and `job` cron runs, the two things that create a
//! container from a project's image.

use std::sync::Arc;

use async_trait::async_trait;
use temps_deployer::compose::{CheckedComposeConfiguration, StackImagesError};
use temps_deployer::image_admission::{
    AdmissionSubject, ImageAdmission, ImageAdmissionDecision, ImageAdmissionRequest,
};
use temps_deployer::{ImageBuilder, LocalImageIdentity};
use temps_workload_images::{ImageAdmissionError, ImageAdmissionService};

use crate::services::DeploymentError;

/// The server's image policy as one deployment is held to it, asked at the
/// moment a container is about to be created. The request was checked long
/// before: a deployment can wait for an approval while the policy changes.
#[derive(Clone)]
pub struct ImagePolicyCheck {
    service: ImageAdmissionService,
    applies: bool,
}

impl ImagePolicyCheck {
    pub fn new(service: ImageAdmissionService) -> Self {
        Self {
            service,
            applies: true,
        }
    }

    /// For a deployment that moves what is already running, because its node
    /// is drained or lost. A policy turned on since does not stop it: what
    /// runs keeps running, here or on another node.
    pub fn for_running_workload(service: ImageAdmissionService) -> Self {
        Self {
            service,
            applies: false,
        }
    }

    /// No rule at all, for a pipeline assembled without a policy store.
    pub fn without_rules() -> Self {
        Self::new(ImageAdmissionService::without_rules())
    }

    /// May `reference`, an image from a registry, start in this environment?
    pub async fn check(
        &self,
        environment_id: i32,
        reference: &str,
    ) -> Result<(), ImageAdmissionError> {
        if self.applies {
            self.service.check(environment_id, reference).await
        } else {
            Ok(())
        }
    }

    /// [`check_stack_images`] for this deployment.
    pub async fn check_stack(
        &self,
        environment_id: i32,
        checked: &CheckedComposeConfiguration,
    ) -> Result<(), StackImageError> {
        if self.applies {
            check_stack_images(&self.service, Some(environment_id), checked).await
        } else {
            Ok(())
        }
    }
}

/// Why the image policy refuses a Compose stack. Shown to the person
/// deploying; the message holds what the Compose file says, which can be the
/// value of a variable.
#[derive(Debug, thiserror::Error)]
pub enum StackImageError {
    #[error("Service '{service}': {refusal}")]
    Refused {
        service: String,
        refusal: ImageAdmissionError,
    },
    #[error("The images of this Compose stack cannot be checked against the image policy: {0}")]
    Unreadable(#[from] StackImagesError),
    #[error(transparent)]
    PolicyUnavailable(ImageAdmissionError),
}

/// May every image a checked Compose configuration takes from a registry run
/// in this environment? Compose is given exactly this configuration, on this
/// host or on a worker. Without a rule nothing about it is examined.
pub async fn check_stack_images(
    policy: &ImageAdmissionService,
    environment_id: Option<i32>,
    checked: &CheckedComposeConfiguration,
) -> Result<(), StackImageError> {
    let rules = policy
        .rules(environment_id)
        .await
        .map_err(StackImageError::PolicyUnavailable)?;
    if !rules.restricts() {
        return Ok(());
    }
    for image in checked.registry_images()? {
        rules
            .check(&image.image)
            .map_err(|refusal| StackImageError::Refused {
                service: image.service,
                refusal,
            })?;
    }
    Ok(())
}

/// What the container will be, and where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageUse {
    pub project_id: i32,
    pub environment_id: i32,
    pub deployment_id: i32,
    /// `None` is the control plane.
    pub node_id: Option<i32>,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Why a container must not be created from an image. Shown to the project's
/// members, in a deployment's log or with a cron's run.
#[derive(Debug, thiserror::Error)]
pub enum ImageCheckError {
    /// The plugin's own words.
    #[error("{reason}")]
    Refused { reason: String },
    /// The server's own image policy, or not knowing what the deployment ran.
    #[error(transparent)]
    NotAllowed(Box<DeploymentError>),
    #[error("Image '{image}' could not be read on {place}: {source}")]
    Unreadable {
        image: String,
        place: String,
        source: BoxError,
    },
    #[error("Image '{image}' could not be checked: {source}")]
    CheckFailed { image: String, source: BoxError },
    #[error("The check on image '{image}' did not finish within {minutes} minutes")]
    TooSlow { image: String, minutes: u64 },
}

impl From<DeploymentError> for ImageCheckError {
    fn from(error: DeploymentError) -> Self {
        Self::NotAllowed(Box::new(error))
    }
}

/// Every check on an image, for a caller that has a node id and no access to its image
/// store.
#[async_trait]
pub trait ImageCheck: Send + Sync {
    /// `Ok(None)`: no rule applies, run the image by its name. `Ok(Some(id))`:
    /// run exactly this image ID. `Err`: do not run it, and why.
    async fn check(
        &self,
        image: &str,
        image_use: ImageUse,
    ) -> Result<Option<String>, ImageCheckError>;
}

#[async_trait]
impl ImageCheck for crate::services::DeploymentService {
    async fn check(
        &self,
        image: &str,
        image_use: ImageUse,
    ) -> Result<Option<String>, ImageCheckError> {
        self.check_image_on_node(image, image_use).await
    }
}

/// How long a check may take before somebody is told what is being waited for.
const QUIET_CHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// Awaits `check`, which can take minutes when it looks inside the image, and
/// runs `explain` once if it is a slow one.
pub(crate) async fn explained_when_slow<T>(
    check: impl std::future::Future<Output = T>,
    explain: impl std::future::Future<Output = ()>,
) -> T {
    tokio::pin!(check);
    match tokio::time::timeout(QUIET_CHECK, &mut check).await {
        Ok(checked) => checked,
        Err(_) => {
            explain.await;
            check.await
        }
    }
}

/// Ask `admission` whether `image`, as `host` holds it, may run. `host` is an
/// error when its image store cannot be reached.
///
/// The name is resolved on the host that will run it, and the answer is an
/// image ID to create the container from: a tag that is moved after the check
/// cannot put another image in its place. Every doubt is a refusal, unless the
/// plugin has no rule for this environment.
///
/// `own_copy` is the control plane's image store, asked for the registry
/// digests a worker does not have.
pub(crate) async fn check_image(
    admission: &dyn ImageAdmission,
    host: Result<Arc<dyn ImageBuilder>, BoxError>,
    own_copy: Option<&dyn ImageBuilder>,
    image: &str,
    image_use: ImageUse,
) -> Result<Option<String>, ImageCheckError> {
    let identified = match host {
        Ok(host) => match host.image_identity(image).await {
            Ok(identity) if identity.id.is_empty() => Err("the host reported no image ID".into()),
            Ok(identity) => Ok((host, identity)),
            Err(error) => Err(error.into()),
        },
        Err(error) => Err(error),
    };
    let (subject, image_id) = match identified {
        Ok((host, mut identity)) => {
            if let (Some(_), Some(own_copy)) = (image_use.node_id, own_copy) {
                identity = with_registry_digests(identity, image, own_copy).await;
            }
            let image_id = identity.id.clone();
            let subject = AdmissionSubject::Image {
                reference: image.to_string(),
                identity,
                host,
            };
            (subject, Ok(image_id))
        }
        Err(source) => {
            let place = match image_use.node_id {
                Some(node_id) => format!("node {node_id}"),
                None => "the control plane".to_string(),
            };
            let error = ImageCheckError::Unreadable {
                image: image.to_string(),
                place,
                source,
            };
            let subject = AdmissionSubject::UnidentifiedImage {
                reference: image.to_string(),
                reason: error.to_string(),
            };
            (subject, Err(error))
        }
    };
    let decision = admission
        .admit(&ImageAdmissionRequest {
            project_id: image_use.project_id,
            environment_id: image_use.environment_id,
            deployment_id: image_use.deployment_id,
            node_id: image_use.node_id,
            subject,
        })
        .await;
    match decision {
        Ok(ImageAdmissionDecision::NotApplicable) => Ok(None),
        Ok(ImageAdmissionDecision::Admit) => image_id.map(Some),
        Ok(ImageAdmissionDecision::Refuse { reason }) => Err(ImageCheckError::Refused { reason }),
        Err(source) => Err(ImageCheckError::CheckFailed {
            image: image.to_string(),
            source,
        }),
    }
}

/// A worker that received the image from this control plane has no registry
/// digest for it. The control plane's own copy has, and it is the same image
/// exactly when the image ID is the same.
async fn with_registry_digests(
    mut identity: LocalImageIdentity,
    image: &str,
    own_copy: &dyn ImageBuilder,
) -> LocalImageIdentity {
    if identity.repo_digests.is_empty() {
        if let Ok(own_copy) = own_copy.image_identity(image).await {
            if own_copy.id == identity.id {
                identity.repo_digests = own_copy.repo_digests;
            }
        }
    }
    identity
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use temps_deployer::BuilderError;

    /// An image store holding one image, or none.
    struct Store(Option<LocalImageIdentity>);

    #[async_trait]
    impl ImageBuilder for Store {
        async fn image_identity(&self, image: &str) -> Result<LocalImageIdentity, BuilderError> {
            self.0
                .clone()
                .ok_or_else(|| BuilderError::ImageNotFound(image.to_string()))
        }

        async fn build_image(
            &self,
            _: temps_deployer::BuildRequest,
        ) -> Result<temps_deployer::BuildResult, BuilderError> {
            unreachable!("only the identity is read")
        }
        async fn build_image_with_callback(
            &self,
            _: temps_deployer::BuildRequestWithCallback,
        ) -> Result<temps_deployer::BuildResult, BuilderError> {
            unreachable!("only the identity is read")
        }
        async fn import_image(&self, _: PathBuf, _: &str) -> Result<String, BuilderError> {
            unreachable!("only the identity is read")
        }
        async fn save_image(&self, _: &str, _: &Path) -> Result<(), BuilderError> {
            unreachable!("only the identity is read")
        }
        async fn extract_from_image(&self, _: &str, _: &str, _: &Path) -> Result<(), BuilderError> {
            unreachable!("only the identity is read")
        }
        async fn list_images(&self) -> Result<Vec<String>, BuilderError> {
            unreachable!("only the identity is read")
        }
        async fn remove_image(&self, _: &str) -> Result<(), BuilderError> {
            unreachable!("only the identity is read")
        }
        async fn inspect_image(&self, _: &str) -> Result<temps_deployer::ImageInfo, BuilderError> {
            unreachable!("only the identity is read")
        }
        fn get_native_platform(&self) -> String {
            "linux/amd64".to_string()
        }
    }

    fn holding(id: &str, digests: &[&str]) -> Arc<dyn ImageBuilder> {
        Arc::new(Store(Some(LocalImageIdentity {
            id: id.to_string(),
            repo_digests: digests.iter().map(|d| d.to_string()).collect(),
        })))
    }

    /// Gives one answer and keeps what it was asked about.
    struct Scripted {
        answer: Result<ImageAdmissionDecision, &'static str>,
        asked: Mutex<Vec<ImageAdmissionRequest>>,
    }

    fn answering(answer: Result<ImageAdmissionDecision, &'static str>) -> Scripted {
        Scripted {
            answer,
            asked: Mutex::new(Vec::new()),
        }
    }

    #[async_trait]
    impl ImageAdmission for Scripted {
        async fn admit(
            &self,
            request: &ImageAdmissionRequest,
        ) -> Result<ImageAdmissionDecision, Box<dyn std::error::Error + Send + Sync>> {
            self.asked.lock().unwrap().push(request.clone());
            self.answer.clone().map_err(Into::into)
        }
    }

    const ON_WORKER: ImageUse = ImageUse {
        project_id: 2,
        environment_id: 3,
        deployment_id: 7,
        node_id: Some(9),
    };

    #[tokio::test(start_paused = true)]
    async fn only_a_slow_check_is_explained_and_it_is_not_asked_twice() {
        for (seconds, explained) in [(1, false), (60, true)] {
            let asked = std::cell::Cell::new(0);
            let said = std::cell::Cell::new(0);
            let answer = explained_when_slow(
                async {
                    asked.set(asked.get() + 1);
                    tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
                    "answer"
                },
                async { said.set(said.get() + 1) },
            )
            .await;
            assert_eq!(answer, "answer");
            assert_eq!(asked.get(), 1);
            assert_eq!(said.get() == 1, explained);
        }
    }

    #[tokio::test]
    async fn an_admitted_image_is_named_by_its_id() {
        let admission = answering(Ok(ImageAdmissionDecision::Admit));
        let checked = check_image(
            &admission,
            Ok(holding("sha256:a", &[])),
            None,
            "app:1",
            ON_WORKER,
        )
        .await;
        assert_eq!(checked.expect("admitted").as_deref(), Some("sha256:a"));
        let asked = admission.asked.lock().unwrap();
        assert_eq!(
            (
                asked[0].project_id,
                asked[0].environment_id,
                asked[0].deployment_id,
                asked[0].node_id
            ),
            (2, 3, 7, Some(9))
        );
    }

    #[tokio::test]
    async fn a_refusal_and_a_broken_check_both_stop_it() {
        for (answer, reason) in [
            (
                Ok(ImageAdmissionDecision::Refuse {
                    reason: "not signed".to_string(),
                }),
                "not signed",
            ),
            (Err("the check broke"), "the check broke"),
        ] {
            let checked = check_image(
                &answering(answer),
                Ok(holding("sha256:a", &[])),
                None,
                "app:1",
                ON_WORKER,
            )
            .await;
            assert!(checked.expect_err("refused").to_string().contains(reason));
        }
    }

    /// Without an image to hold the container to, a yes is worth nothing. An
    /// environment without a rule is not affected.
    #[tokio::test]
    async fn an_image_that_cannot_be_read_runs_only_where_there_is_no_rule() {
        type Host = fn() -> Result<Arc<dyn ImageBuilder>, BoxError>;
        let unreadable: [Host; 3] = [
            || Err("no agent".into()),
            || Ok(Arc::new(Store(None))),
            || Ok(holding("", &[])),
        ];
        for host in unreadable {
            let admission = answering(Ok(ImageAdmissionDecision::Admit));
            let refused = check_image(&admission, host(), None, "app:1", ON_WORKER).await;
            assert!(refused
                .expect_err("refused")
                .to_string()
                .contains("could not be read on node 9"));
            assert!(matches!(
                admission.asked.lock().unwrap()[0].subject,
                AdmissionSubject::UnidentifiedImage { .. }
            ));

            let no_rule = answering(Ok(ImageAdmissionDecision::NotApplicable));
            let carried_on = check_image(&no_rule, host(), None, "app:1", ON_WORKER).await;
            assert_eq!(carried_on.expect("no rule"), None);
        }
    }

    /// An image exported to a worker loses its registry digest there. The
    /// control plane's copy supplies it, but only for the same image.
    #[tokio::test]
    async fn a_worker_copy_takes_the_registry_digest_of_the_same_image_only() {
        let own_copy = holding("sha256:a", &["registry.example.test/app@sha256:abc"]);
        for (held, digests) in [
            ("sha256:a", vec!["registry.example.test/app@sha256:abc"]),
            ("sha256:b", vec![]),
        ] {
            let admission = answering(Ok(ImageAdmissionDecision::Admit));
            check_image(
                &admission,
                Ok(holding(held, &[])),
                Some(own_copy.as_ref()),
                "app:1",
                ON_WORKER,
            )
            .await
            .expect("admitted");
            let asked = admission.asked.lock().unwrap();
            match &asked[0].subject {
                AdmissionSubject::Image { identity, .. } => {
                    assert_eq!(identity.repo_digests, digests)
                }
                _ => panic!("the image was readable"),
            }
        }
    }
}
