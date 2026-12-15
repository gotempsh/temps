// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Comparing image references the way Docker resolves them.

/// The one spelling an image reference is compared by, so that every way of
/// writing a Docker Hub name matches the others: `nginx:1`,
/// `docker.io/nginx:1`, `index.docker.io/library/nginx:1` and
/// `docker.io/library/nginx:1` all give `docker.io/library/nginx:1`, and
/// `org/app:1` gives `docker.io/org/app:1`. Docker resolves all of them to the
/// same local image, so a protection recorded under one spelling must cover a
/// candidate recorded under another.
///
/// A reference that names a registry host (its first component has a `.` or
/// `:`, or is `localhost`) keeps its registry, and a bare image ID is
/// returned unchanged.
///
/// A reference with neither a tag nor a digest gets `:latest`, the tag
/// Docker pulls and stores it under: `nginx` gives
/// `docker.io/library/nginx:latest`, so a deployment that recorded `nginx`
/// matches the local `nginx:latest` tag.
///
/// `temps-docker-housekeeping` has the same rule in SQL; keep them in
/// step.
pub fn canonical_image_reference(reference: &str) -> String {
    if reference.is_empty() || reference.starts_with("sha256:") {
        return reference.to_string();
    }
    let canonical = canonical_repository_spelling(reference);
    let has_tag = canonical
        .rsplit('/')
        .next()
        .is_some_and(|last| last.contains(':'));
    if canonical.contains('@') || has_tag {
        canonical
    } else {
        format!("{canonical}:latest")
    }
}

/// [`canonical_image_reference`] before the default tag: the registry and
/// repository spelled one way, tag or digest kept as written.
fn canonical_repository_spelling(reference: &str) -> String {
    let reference = match reference.strip_prefix("index.docker.io/") {
        Some(rest) => format!("docker.io/{rest}"),
        None => reference.to_string(),
    };
    if let Some(rest) = reference.strip_prefix("docker.io/") {
        return if rest.contains('/') {
            reference
        } else {
            format!("docker.io/library/{rest}")
        };
    }
    match reference.split_once('/') {
        None => format!("docker.io/library/{reference}"),
        Some((first, _)) if first.contains('.') || first.contains(':') || first == "localhost" => {
            reference
        }
        Some(_) => format!("docker.io/{reference}"),
    }
}
