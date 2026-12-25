// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a deployment's jobs and logs say about other deployments, taken out
//! for a reader confined to the deployment's own environment.
//!
//! A deployment can run an image that another one built: an identical build's
//! (ADR 114), or the one it was promoted from. The build log names that
//! deployment by its ID, and the image is named after it
//! (`<deployment slug>:latest`). That deployment can be of another
//! environment, and nothing in the text says of which, so such a reader is
//! only told that it was another deployment.
//!
//! An image is not recognised by what its name looks like. The jobs record
//! the exact names of the images they took over, and those are left out.

use std::collections::BTreeSet;

use temps_entities::deployment_jobs;

use super::REUSED_IMAGE_FROM_DEPLOYMENT_OUTPUT;

/// How a line names a deployment, before its ID.
const NUMBERED: &str = "deployment #";
/// What precedes the image in the description of a job that deploys an image
/// taken over from another deployment.
const TAKEN_OVER: &str = ": deploy image ";
/// What surrounds the reason in the build-log line about an identical build
/// whose image is not reused. The reason quotes that image, which nothing
/// else records.
const REFUSED: &str = " cannot be reused: ";
const REFUSED_END: &str = ". This deployment does not depend on it";

const ANOTHER_DEPLOYMENT: &str = "another deployment";
const ANOTHER_IMAGE: &str = "[another deployment's image]";

/// The description of the deploy job of a promotion or a rollback (`action`),
/// which runs an image as it is.
pub(crate) fn describe_taken_over_image(action: &str, image: &str) -> String {
    format!("{action}{TAKEN_OVER}{image}")
}

/// The build-log line for the image of deployment `deployment_id`'s identical
/// build that is not reused.
pub(super) fn describe_refused_image(deployment_id: i32, reason: &str) -> String {
    format!(
        "The image of an identical build ({NUMBERED}{deployment_id}){REFUSED}{reason}{REFUSED_END}"
    )
}

/// The deployments that the jobs of one deployment name besides itself.
pub(crate) struct OtherDeployments {
    own: i32,
    /// The images this deployment took over, by the names its jobs recorded,
    /// longest first: one can be the start of another.
    images: Vec<String>,
}

impl OtherDeployments {
    pub(crate) fn of(deployment_id: i32, jobs: &[deployment_jobs::Model]) -> Self {
        let mut images = BTreeSet::new();
        for job in jobs {
            let described = job.description.as_deref().unwrap_or_default();
            if let Some((_, image)) = described.split_once(TAKEN_OVER) {
                images.insert(image);
            }
            let Some(outputs) = &job.outputs else {
                continue;
            };
            if outputs.get(REUSED_IMAGE_FROM_DEPLOYMENT_OUTPUT).is_none() {
                continue;
            }
            images.extend(outputs.get("image_tag").and_then(|tag| tag.as_str()));
            images.extend(
                outputs
                    .get("image_tags_by_platform")
                    .and_then(|tags| tags.as_object())
                    .into_iter()
                    .flat_map(|tags| tags.values())
                    .filter_map(|tag| tag.as_str()),
            );
        }
        let mut images: Vec<String> = images
            .into_iter()
            .filter(|image| !image.is_empty())
            .map(str::to_string)
            .collect();
        images.sort_by_key(|image| std::cmp::Reverse(image.len()));
        Self {
            own: deployment_id,
            images,
        }
    }

    /// `text` with every other deployment it names left unnamed.
    pub(crate) fn unnamed_in(&self, text: &str) -> String {
        let mut shown = without_refusal_reasons(text);
        for image in &self.images {
            if shown.contains(image.as_str()) {
                shown = shown.replace(image.as_str(), ANOTHER_IMAGE);
            }
        }
        self.without_numbers(&shown)
    }

    fn without_numbers(&self, text: &str) -> String {
        let mut shown = String::with_capacity(text.len());
        let mut copied = 0;
        for (start, prefix) in text.match_indices(NUMBERED) {
            let id_at = start + prefix.len();
            let digits = text[id_at..]
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(text.len() - id_at);
            let id = &text[id_at..id_at + digits];
            if id.is_empty() || id.parse() == Ok(self.own) {
                continue;
            }
            shown.push_str(&text[copied..start]);
            shown.push_str(ANOTHER_DEPLOYMENT);
            copied = id_at + digits;
        }
        shown.push_str(&text[copied..]);
        shown
    }
}

/// `text` without why the image of an identical build is not reused. A line
/// that does not say where the reason ends loses the rest of it.
fn without_refusal_reasons(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let Some((before, after)) = line
                .split_once(REFUSED)
                .filter(|(before, _)| before.contains(NUMBERED))
            else {
                return line.to_string();
            };
            let after = match after.rfind(REFUSED_END) {
                Some(end) => &after[end..],
                None if line.ends_with('\n') => "\n",
                None => "",
            };
            format!("{before}{REFUSED}{ANOTHER_IMAGE} is not available{after}")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(
        description: Option<&str>,
        outputs: Option<serde_json::Value>,
    ) -> deployment_jobs::Model {
        let now = chrono::Utc::now();
        deployment_jobs::Model {
            id: 1,
            deployment_id: 42,
            job_id: "deploy_container".to_string(),
            job_type: "DeployImageJob".to_string(),
            name: "Deploy Container".to_string(),
            description: description.map(str::to_string),
            status: temps_entities::types::JobStatus::Success,
            log_id: "log".to_string(),
            job_config: None,
            outputs,
            dependencies: None,
            execution_order: None,
            created_at: now,
            updated_at: now,
            started_at: None,
            finished_at: None,
            error_message: None,
        }
    }

    /// The image keeps the name of the deployment that built it, whether this
    /// one was promoted from it or reused its build.
    #[test]
    fn the_image_of_another_deployment_is_left_out() {
        let promoted = describe_taken_over_image("Promote", "web-41:latest");
        let others = OtherDeployments::of(42, &[job(Some(&promoted), None)]);
        assert_eq!(
            others.unnamed_in(&promoted),
            "Promote: deploy image [another deployment's image]"
        );
        assert_eq!(
            others.unnamed_in("pinned reg.example/web-41:latest@sha256:0a, not web-42:latest"),
            "pinned reg.example/[another deployment's image]@sha256:0a, not web-42:latest"
        );

        let reused = serde_json::json!({
            REUSED_IMAGE_FROM_DEPLOYMENT_OUTPUT: 41,
            "image_tag": "web-41:latest",
            "image_tags_by_platform": {
                "linux/amd64": "web-41:latest",
                "linux/arm64": "web-41:latest-arm64",
            },
        });
        let others = OtherDeployments::of(42, &[job(None, Some(reused))]);
        assert_eq!(
            others.unnamed_in("Starting web-41:latest\nand web-41:latest-arm64"),
            "Starting [another deployment's image]\nand [another deployment's image]"
        );
    }

    /// Nothing but the reason itself records the name of an image that is
    /// not reused, and the reason can repeat it in any form.
    #[test]
    fn the_reason_an_image_is_not_reused_is_left_out() {
        let others = OtherDeployments::of(42, &[]);
        let refused = describe_refused_image(
            41,
            "the control plane no longer holds 'web-41:latest' (No such image. web-41)",
        );
        let shown = "The image of an identical build (another deployment) cannot be reused: \
                     [another deployment's image] is not available. This deployment does not \
                     depend on it";
        assert_eq!(others.unnamed_in(&refused), shown);
        // As the log stores it, between other lines.
        assert_eq!(
            others.unnamed_in(&format!("a\n{{\"message\":\"{refused}\",\"line\":2}}\nb\n")),
            format!("a\n{{\"message\":\"{shown}\",\"line\":2}}\nb\n")
        );
        // Cut off before the reason ends.
        let cut = refused.split_once(" (No").expect("reason").0;
        assert!(!others.unnamed_in(&format!("{cut}\nb")).contains("web-41"));
    }

    /// Nothing else changes: this deployment itself, its own image, and text
    /// that only looks similar.
    #[test]
    fn other_text_is_left_as_it_is() {
        let own = serde_json::json!({ "image_tag": "web-42:latest" });
        let jobs = [job(Some("Build Docker image from source"), Some(own))];
        let others = OtherDeployments::of(42, &jobs);
        for text in [
            "",
            "ópera deployment #42 deployment # deployment #x",
            "Built web-42:latest from node-20:latest",
            "refused by temps-postgres-main:5432",
            "the cache cannot be reused: it is too old\n",
        ] {
            assert_eq!(others.unnamed_in(text), text);
        }
        assert_eq!(
            others.unnamed_in("see deployment #41, deployment #420 and deployment #99999999999"),
            "see another deployment, another deployment and another deployment"
        );
    }
}
