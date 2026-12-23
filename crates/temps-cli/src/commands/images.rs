// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps images`: the images this binary runs, without a server, a database
//! or a Docker daemon, so they can be mirrored before the first start.

use std::io::Write;

use clap::Args;
use temps_infra::{release_images, ReleaseImage};

/// List the database and helper images this release runs, by digest
#[derive(Args)]
#[command(after_help = "Copy every image to a mirror before installing:\n  \
                  temps images | while read -r image; do docker pull \"$image\"; done")]
pub struct ImagesCommand {
    /// Print what each image is for, as JSON
    #[arg(long)]
    json: bool,
}

impl ImagesCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        let mut out = std::io::stdout().lock();
        match write!(out, "{}", render(&release_images(), self.json)?) {
            // `temps images | head` closes the pipe early. That is not a failure.
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            other => Ok(other?),
        }
    }
}

/// One reference per line, for a shell loop; or everything, as JSON.
fn render(images: &[ReleaseImage], json: bool) -> anyhow::Result<String> {
    if json {
        return Ok(format!("{}\n", serde_json::to_string_pretty(images)?));
    }
    Ok(images
        .iter()
        .map(|image| format!("{}\n", image.reference))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_output_is_one_pullable_reference_per_line() {
        let output = render(&release_images(), false).expect("render");
        assert_eq!(output.lines().count(), release_images().len());
        for line in output.lines() {
            assert!(
                line.contains("@sha256:") && !line.contains(char::is_whitespace),
                "{line}"
            );
        }
    }

    #[test]
    fn json_output_says_what_each_image_is_for() {
        let output = render(&release_images(), true).expect("render");
        let images: Vec<serde_json::Value> = serde_json::from_str(&output).expect("valid JSON");
        assert!(images
            .iter()
            .all(|image| !image["purpose"].as_str().unwrap_or_default().is_empty()));
    }
}
