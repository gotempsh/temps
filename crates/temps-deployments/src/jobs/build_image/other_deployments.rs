// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a deployment's jobs and logs say about other deployments, taken out
//! for a reader confined to the deployment's own environment.
//!
//! A deployment can run an image that another one built: an identical build's
//! (ADR 114), or the one it was promoted from. The build log names that
//! deployment by its ID, and so does the tag Temps gives an image it builds
//! (`temps-<project>:<deployment>`), wherever a line names the image. That
//! deployment can be of another environment, and nothing in the text says of
//! which, so such a reader is only told that it was another deployment.

use std::collections::BTreeSet;

use temps_entities::deployment_jobs;

use super::REUSED_IMAGE_FROM_DEPLOYMENT_OUTPUT;

/// How a line names a deployment, before its ID.
const NUMBERED: &str = "deployment #";
/// How the tag of an image Temps built starts.
const BUILT_IMAGE: &str = "temps-";

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Named {
    ByNumber,
    ByImage,
}

/// A place in a text that names a deployment: its byte range and the ID.
struct Mention {
    start: usize,
    end: usize,
    id: i32,
    named: Named,
}

/// The ID `text` starts with, and its length.
fn leading_id(text: &str) -> Option<(i32, usize)> {
    let length = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    Some((text[..length].parse().ok()?, length))
}

/// Every place `text` could name a deployment, in order.
fn mentions(text: &str) -> Vec<Mention> {
    let numbered = text.match_indices(NUMBERED).filter_map(|(start, prefix)| {
        let id_at = start + prefix.len();
        let (id, length) = leading_id(&text[id_at..])?;
        Some(Mention {
            start,
            end: id_at + length,
            id,
            named: Named::ByNumber,
        })
    });
    let images = text
        .match_indices(BUILT_IMAGE)
        .filter_map(|(start, prefix)| {
            let slug_at = start + prefix.len();
            let slug = text[slug_at..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))?;
            let tag = text[slug_at + slug..].strip_prefix(':')?;
            let (id, length) = leading_id(tag)?;
            Some(Mention {
                start,
                end: slug_at + slug + 1 + length,
                id,
                named: Named::ByImage,
            })
        });
    let mut found: Vec<Mention> = numbered.chain(images).collect();
    found.sort_by_key(|mention| mention.start);
    found
}

/// The deployments that the jobs of one deployment name besides itself.
pub(crate) struct OtherDeployments {
    own: i32,
    /// Deployments whose image this one runs. An image is recognised by
    /// these IDs only: `temps-<name>:<number>` is also how a service's
    /// address and port look.
    builders: BTreeSet<i32>,
}

impl OtherDeployments {
    pub(crate) fn of(deployment_id: i32, jobs: &[deployment_jobs::Model]) -> Self {
        let mut builders = BTreeSet::new();
        for job in jobs {
            // "Promote: deploy image temps-web:41"
            let described = job.description.as_deref().unwrap_or_default();
            builders.extend(
                mentions(described)
                    .iter()
                    .filter(|mention| mention.named == Named::ByImage)
                    .map(|mention| mention.id),
            );
            builders.extend(
                job.outputs
                    .as_ref()
                    .and_then(|outputs| outputs.get(REUSED_IMAGE_FROM_DEPLOYMENT_OUTPUT))
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|id| i32::try_from(id).ok()),
            );
        }
        Self {
            own: deployment_id,
            builders,
        }
    }

    /// `text` with every other deployment it names left unnamed.
    pub(crate) fn unnamed_in(&self, text: &str) -> String {
        let found = mentions(text);
        // An image refused for reuse is named next to its deployment's
        // number, and nowhere among the jobs.
        let numbered: BTreeSet<i32> = found
            .iter()
            .filter(|mention| mention.named == Named::ByNumber)
            .map(|mention| mention.id)
            .collect();
        let mut shown = String::with_capacity(text.len());
        let mut copied = 0;
        for mention in found {
            let other = mention.id != self.own && mention.start >= copied;
            let instead = match mention.named {
                Named::ByNumber if other => "another deployment",
                Named::ByImage
                    if other
                        && (self.builders.contains(&mention.id)
                            || numbered.contains(&mention.id)) =>
                {
                    "[another deployment's image]"
                }
                _ => continue,
            };
            shown.push_str(&text[copied..mention.start]);
            shown.push_str(instead);
            copied = mention.end;
        }
        shown.push_str(&text[copied..]);
        shown
    }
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

    /// The image keeps the tag of the deployment that built it, whether this
    /// one was promoted from it or reused its build.
    #[test]
    fn the_tag_of_another_deployments_image_is_left_out() {
        for jobs in [
            [job(Some("Promote: deploy image temps-web:41"), None)],
            [job(
                None,
                Some(serde_json::json!({ REUSED_IMAGE_FROM_DEPLOYMENT_OUTPUT: 41 })),
            )],
        ] {
            let others = OtherDeployments::of(42, &jobs);
            assert_eq!(
                others.unnamed_in(
                    "Starting temps-web:41\npinned reg.example/temps-web:41@sha256:0a\n\
                     temps-shop:41-arm64, temps-web:42, temps-web:410"
                ),
                "Starting [another deployment's image]\n\
                 pinned reg.example/[another deployment's image]@sha256:0a\n\
                 [another deployment's image]-arm64, temps-web:42, temps-web:410"
            );
        }
    }

    #[test]
    fn an_image_named_with_its_deployments_number_is_left_out() {
        let others = OtherDeployments::of(42, &[]);
        assert_eq!(
            others.unnamed_in(
                "The image of an identical build (deployment #41) cannot be reused: the control \
                 plane no longer holds 'temps-shop:41' (gone)"
            ),
            "The image of an identical build (another deployment) cannot be reused: the control \
             plane no longer holds '[another deployment's image]' (gone)"
        );
    }

    /// Nothing else changes: this deployment itself, addresses that look
    /// like an image, and numbers that are no ID.
    #[test]
    fn other_text_is_left_as_it_is() {
        let others = OtherDeployments::of(42, &[job(Some("Build Docker image from source"), None)]);
        for text in [
            "",
            "ópera deployment #42 deployment # deployment #x",
            "refused by temps-postgres-main:5432",
            "temps- temps-web temps-web: temps-web:latest temps-web:99999999999",
            "Step 1 of 41, tearing down deployment 40",
        ] {
            assert_eq!(others.unnamed_in(text), text);
        }
        assert_eq!(
            others.unnamed_in("see deployment #41"),
            "see another deployment"
        );
    }
}
