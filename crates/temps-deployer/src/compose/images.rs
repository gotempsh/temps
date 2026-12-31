// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The registry images a checked Compose configuration starts or mounts, for
//! a policy that decides about images.

use std::collections::BTreeMap;

use thiserror::Error;
use yaml_serde::{Mapping, Value};

use super::bind_sources::is_image_mount;
use super::{CheckedComposeConfiguration, ComposeExecutor};

/// One image Compose would take from a registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackImage {
    pub service: String,
    /// The reference as Compose gets it, with variables already substituted.
    /// It can hold the value of one: redact it before showing it.
    pub image: String,
}

/// Why the images of a stack cannot be listed. A policy has to refuse the
/// stack then: Compose might start something it was never asked about.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StackImagesError {
    #[error("the {document} is not valid YAML")]
    InvalidYaml { document: &'static str },
    #[error(
        "the {document} uses {feature}, which this server cannot resolve because it has no \
         Docker Compose. Write the services out in one file, or give this server Docker Compose"
    )]
    Unresolved {
        document: &'static str,
        feature: &'static str,
    },
    #[error("the {field} of service '{service}' is not plain text")]
    NotText {
        service: String,
        field: &'static str,
    },
    #[error("service '{service}' has neither `image` nor `build`")]
    NoImage { service: String },
}

/// What the files say about one service, the later file over the earlier.
#[derive(Default)]
struct Service {
    image: Option<String>,
    built: bool,
    pull_policy: Option<String>,
    mounted: Vec<String>,
}

impl CheckedComposeConfiguration {
    /// Every image this configuration takes from a registry, in service
    /// order: what a service without `build` runs, what a service with one
    /// may pull instead of building, and what is mounted with `type: image`.
    /// Base images of a build are not listed.
    pub fn registry_images(&self) -> Result<Vec<StackImage>, StackImagesError> {
        let mut images = Vec::new();
        for (name, service) in self.services()? {
            let may_pull = !service.built
                || service
                    .pull_policy
                    .as_deref()
                    .is_some_and(|policy| !matches!(policy, "build" | "never"));
            match service.image {
                Some(image) if may_pull => images.push(StackImage {
                    service: name.clone(),
                    image,
                }),
                None if !service.built => return Err(StackImagesError::NoImage { service: name }),
                Some(_) | None => {}
            }
            images.extend(service.mounted.into_iter().map(|image| StackImage {
                service: name.clone(),
                image,
            }));
        }
        Ok(images)
    }

    /// The services whose image is built from source, by name.
    pub fn built_services(&self) -> Result<Vec<String>, StackImagesError> {
        Ok(self
            .services()?
            .into_iter()
            .filter_map(|(name, service)| service.built.then_some(name))
            .collect())
    }

    fn services(&self) -> Result<BTreeMap<String, Service>, StackImagesError> {
        let mut services = BTreeMap::new();
        read_services("Compose file", &self.content, &mut services)?;
        if let Some(content) = self.override_content.as_deref() {
            read_services("Compose override", content, &mut services)?;
        }
        Ok(services)
    }
}

fn read_services(
    document: &'static str,
    content: &str,
    services: &mut BTreeMap<String, Service>,
) -> Result<(), StackImagesError> {
    if content.trim().is_empty() {
        return Ok(());
    }
    let unresolved = |feature| StackImagesError::Unresolved { document, feature };
    let mut root: Value =
        yaml_serde::from_str(content).map_err(|_| StackImagesError::InvalidYaml { document })?;
    root.apply_merge()
        .map_err(|_| unresolved("YAML merge keys"))?;
    if ComposeExecutor::contains_compose_tag(&root) {
        return Err(unresolved("Compose merge tags"));
    }
    if root.get("include").is_some() {
        return Err(unresolved("`include`"));
    }
    let Some(definitions) = root.get("services").and_then(Value::as_mapping) else {
        return Ok(());
    };
    for (name, definition) in definitions {
        let name = match name {
            Value::String(name) => name.clone(),
            other => {
                return Err(StackImagesError::NotText {
                    service: format!("{other:?}"),
                    field: "name",
                })
            }
        };
        let service = services.entry(name.clone()).or_default();
        let Some(definition) = definition.as_mapping() else {
            continue;
        };
        if definition.contains_key("extends") {
            return Err(unresolved("`extends`"));
        }
        if let Some(image) = text(definition, &name, "image")? {
            service.image = Some(image);
        }
        if let Some(policy) = text(definition, &name, "pull_policy")? {
            service.pull_policy = Some(policy);
        }
        service.built |= definition
            .get("build")
            .is_some_and(|build| !build.is_null());
        let volumes = definition.get("volumes").and_then(Value::as_sequence);
        for volume in volumes.into_iter().flatten() {
            if is_image_mount(volume) {
                let source = volume
                    .as_mapping()
                    .map(|volume| text(volume, &name, "source"));
                service.mounted.extend(source.transpose()?.flatten());
            }
        }
    }
    Ok(())
}

/// A field that must be a string when it is there at all.
fn text(
    mapping: &Mapping,
    service: &str,
    field: &'static str,
) -> Result<Option<String>, StackImagesError> {
    match mapping.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(StackImagesError::NotText {
            service: service.to_string(),
            field,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::super::{ResolvedComposeConfiguration, SubstitutedValues};
    use super::*;

    fn checked(content: &str, over: Option<&str>) -> CheckedComposeConfiguration {
        CheckedComposeConfiguration {
            resolved_content: content.to_string(),
            content: content.to_string(),
            override_content: over.map(str::to_string),
            rewrites: Vec::new(),
            resolution: ResolvedComposeConfiguration {
                content: content.to_string(),
                override_content: over.map(str::to_string),
                resolution_reasons: Vec::new(),
                needs_merge_to_read: false,
                command: None,
                unset_variables: BTreeSet::new(),
                referenced_variables: BTreeSet::new(),
                deferred_required_variables: BTreeSet::new(),
                referenced_sources: Vec::new(),
                substituted_values: SubstitutedValues::default(),
                rewrites: Vec::new(),
                notes: Vec::new(),
            },
        }
    }

    fn images(content: &str, over: Option<&str>) -> Vec<(String, String)> {
        checked(content, over)
            .registry_images()
            .unwrap()
            .into_iter()
            .map(|image| (image.service, image.image))
            .collect()
    }

    fn named(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(service, image)| (service.to_string(), image.to_string()))
            .collect()
    }

    #[test]
    fn the_override_decides_which_image_a_service_runs() {
        let base = "services:\n  web:\n    image: a\n  db:\n    image: b\n";
        let over = "services:\n  web:\n    image: c\n  extra:\n    image: d\n";

        assert_eq!(
            images(base, Some(over)),
            named(&[("db", "b"), ("extra", "d"), ("web", "c")])
        );
        // An override that says nothing about the image leaves it alone.
        assert_eq!(
            images(
                base,
                Some("services:\n  web:\n    image: null\n    init: true\n")
            ),
            named(&[("db", "b"), ("web", "a")])
        );
    }

    #[test]
    fn a_built_service_counts_only_when_compose_may_pull_it_instead() {
        let built =
            |policy: &str| format!("services:\n  web:\n    build: .\n    image: pulled\n{policy}");
        assert_eq!(images(&built(""), None), named(&[]));
        assert_eq!(images(&built("    pull_policy: build\n"), None), named(&[]));
        assert_eq!(
            images(&built("    pull_policy: always\n"), None),
            named(&[("web", "pulled")])
        );
    }

    #[test]
    fn an_image_mounted_as_files_counts_too() {
        let content = "services:\n  web:\n    build: .\n    volumes:\n      - ./a:/a\n      \
                       - type: image\n        source: assets:1\n        target: /assets\n";
        assert_eq!(images(content, None), named(&[("web", "assets:1")]));
    }

    #[test]
    fn a_merge_key_brings_its_image_along() {
        let content = "x-app: &app\n  image: shared\nservices:\n  web:\n    <<: *app\n";
        assert_eq!(images(content, None), named(&[("web", "shared")]));
    }

    #[test]
    fn what_only_compose_can_resolve_is_never_guessed() {
        let web = "services:\n  web:\n    image: a\n";
        let cases = [
            ("include:\n  - other.yml\n", None, "`include`"),
            (
                "services:\n  web:\n    image: a\n    extends:\n      service: b\n",
                None,
                "`extends`",
            ),
            (
                web,
                Some("services:\n  web:\n    image: !reset null\n"),
                "Compose merge tags",
            ),
            (
                web,
                Some("services:\n  web:\n    extends:\n      service: b\n"),
                "`extends`",
            ),
        ];
        for (content, over, expected) in cases {
            match checked(content, over).registry_images() {
                Err(StackImagesError::Unresolved { feature, .. }) => assert_eq!(feature, expected),
                other => panic!("{content}: {other:?}"),
            }
        }
        for (content, expected) in [
            ("services: [", "valid YAML"),
            ("services:\n  web:\n    image: [a]\n", "'web'"),
            ("services:\n  web:\n    init: true\n", "'web'"),
        ] {
            let error = checked(content, None)
                .registry_images()
                .expect_err(content)
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }
}
