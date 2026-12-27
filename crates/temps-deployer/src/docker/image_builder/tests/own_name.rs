// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an imported image is called, and which images a build uses, on a real
//! Docker daemon with both of its builders.

use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};

/// The daemon to test with, and its architecture.
async fn daemon() -> Option<(Docker, String)> {
    let docker = match Docker::connect_with_defaults() {
        Ok(docker) => docker,
        Err(error) => {
            println!("Docker is not available, skipping: {error}");
            return None;
        }
    };
    if let Err(error) = docker.ping().await {
        println!("Docker is not available, skipping: {error}");
        return None;
    }
    let version = docker.version().await.expect("the daemon's version");
    Some((docker, version.arch.unwrap_or_else(|| "amd64".to_string())))
}

fn add(archive: &mut tar::Builder<Vec<u8>>, path: &str, content: &[u8]) {
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(content.len() as u64);
    archive.append_data(&mut header, path, content).unwrap();
}

/// Adds `content` under its digest, as an OCI image layout does.
fn add_blob(archive: &mut tar::Builder<Vec<u8>>, content: &[u8]) -> String {
    let digest = Sha256::digest(content)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    add(archive, &format!("blobs/sha256/{digest}"), content);
    digest
}

/// An archive as `docker save` writes it, of an image that holds the file
/// `/site/who.txt` with `name` in it, and that is called `name` in every place an
/// archive has for names.
fn archive_called(name: &str, architecture: &str) -> Vec<u8> {
    let (repository, tag) = name.rsplit_once(':').unwrap();
    let mut layer = tar::Builder::new(Vec::new());
    add(&mut layer, "site/who.txt", name.as_bytes());
    let layer = layer.into_inner().unwrap();

    let mut archive = tar::Builder::new(Vec::new());
    let layer_digest = add_blob(&mut archive, &layer);
    let config = json!({
        "architecture": architecture,
        "os": "linux",
        "config": {"Cmd": ["/app"]},
        "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{layer_digest}")]},
    })
    .to_string();
    let config_digest = add_blob(&mut archive, config.as_bytes());
    let annotations = json!({
        "io.containerd.image.name": name,
        "org.opencontainers.image.ref.name": name,
    });
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": format!("sha256:{config_digest}"),
            "size": config.len(),
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": format!("sha256:{layer_digest}"),
            "size": layer.len(),
        }],
    })
    .to_string();
    let manifest_digest = add_blob(&mut archive, manifest.as_bytes());
    let nested = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": format!("sha256:{manifest_digest}"),
            "size": manifest.len(),
            "platform": {"architecture": architecture, "os": "linux"},
            "annotations": annotations,
        }],
    })
    .to_string();
    let nested_digest = add_blob(&mut archive, nested.as_bytes());
    add(
        &mut archive,
        "oci-layout",
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    );
    let index = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "digest": format!("sha256:{nested_digest}"),
            "size": nested.len(),
            "annotations": annotations,
        }],
    });
    add(&mut archive, "index.json", index.to_string().as_bytes());
    let docker = json!([{
        "Config": format!("blobs/sha256/{config_digest}"),
        "Layers": [format!("blobs/sha256/{layer_digest}")],
        "RepoTags": [name],
    }]);
    add(&mut archive, "manifest.json", docker.to_string().as_bytes());
    let names = json!({repository: {tag: layer_digest}});
    add(&mut archive, "repositories", names.to_string().as_bytes());
    archive.into_inner().unwrap()
}

fn stream_of(archive: Vec<u8>) -> ImageImportStream {
    Box::pin(futures::stream::once(async {
        Ok(bytes::Bytes::from(archive))
    }))
}

/// Everything one test makes in the daemon, found by a part of its name that
/// nothing else has.
struct Made {
    docker: Docker,
    network: String,
    marker: String,
}

impl Made {
    fn new(docker: &Docker) -> Self {
        let marker = uuid::Uuid::new_v4().simple().to_string();
        Self {
            docker: docker.clone(),
            network: format!("temps-test-own-name-{marker}"),
            marker,
        }
    }

    async fn names(&self) -> Vec<String> {
        let images = self
            .docker
            .list_images(None::<bollard::query_parameters::ListImagesOptions>)
            .await
            .unwrap();
        let mut names: Vec<_> = images
            .into_iter()
            .flat_map(|image| image.repo_tags)
            .filter(|name| name.contains(&self.marker))
            .collect();
        names.sort();
        names
    }

    async fn remove(self) {
        for name in self.names().await {
            drop(
                self.docker
                    .remove_image(
                        &name,
                        None::<bollard::query_parameters::RemoveImageOptions>,
                        None,
                    )
                    .await,
            );
        }
        drop(self.docker.remove_network(&self.network).await);
    }

    /// Build `dockerfile` as `result`, and return what `/site/who.txt` holds.
    async fn build(
        &self,
        buildkit: bool,
        dockerfile: &str,
        result: &str,
        pull_base_images: bool,
    ) -> Result<String, BuilderError> {
        let runtime = DockerRuntime::new(
            Arc::new(self.docker.clone()),
            buildkit,
            self.network.clone(),
        );
        let context = TempDir::new().unwrap();
        std::fs::write(context.path().join("Dockerfile"), dockerfile).unwrap();
        let logs = TempDir::new().unwrap();
        let built = runtime
            .build_image_with_callback(crate::BuildRequestWithCallback {
                request: BuildRequest {
                    pull_base_images,
                    labels: Default::default(),
                    registry_credentials: Default::default(),
                    build_secrets: Default::default(),
                    cache_from: Vec::new(),
                    image_name: result.to_string(),
                    context_path: context.path().to_path_buf(),
                    dockerfile_path: None,
                    build_args: HashMap::new(),
                    build_args_buildkit: HashMap::new(),
                    platform: None,
                    log_path: logs.path().join("build.log"),
                },
                log_callback: None,
                output_secrets: Default::default(),
            })
            .await?;
        let target = TempDir::new().unwrap();
        let site = target.path().join("site");
        runtime
            .extract_from_image(&built.image_name, "/site", &site)
            .await?;
        Ok(std::fs::read_to_string(site.join("who.txt")).unwrap())
    }
}

fn uses(image: &str) -> [String; 2] {
    [
        format!("FROM {image}\nLABEL built=1\n"),
        format!("FROM scratch\nCOPY --from={image} /site /site\nCMD [\"/app\"]\n"),
    ]
}

/// An image is stored under the name it was imported as. The names its
/// archive carries exist for no build, and the image itself works.
#[tokio::test]
#[serial]
async fn an_imported_image_has_only_the_name_it_was_given() {
    let Some((docker, architecture)) = daemon().await else {
        return;
    };
    let made = Made::new(&docker);
    // Nothing answers there, so a build that has to ask fails at once.
    let carried = format!("127.0.0.1:1/temps-test-{}/base:1", made.marker);
    let given = format!("temps.internal/test-{}/upload:immutable", made.marker);
    let result = format!("temps-test-{}/result:1", made.marker);

    let archive = archive_called(&carried, &architecture);
    let imported = import_stream_into_docker(&docker, stream_of(archive), &given).await;
    let names = made.names().await;
    let mut wrong = Vec::new();
    for buildkit in [true, false] {
        for dockerfile in uses(&carried) {
            if let Ok(who) = made.build(buildkit, &dockerfile, &result, false).await {
                wrong.push(format!("buildkit={buildkit} {dockerfile:?} used {who}"));
            }
        }
        for dockerfile in uses(&given) {
            let who = made.build(buildkit, &dockerfile, &result, false).await;
            if !who.as_ref().is_ok_and(|who| *who == carried) {
                wrong.push(format!("buildkit={buildkit} {dockerfile:?} gave {who:?}"));
            }
        }
    }
    made.remove().await;

    assert_eq!(imported.unwrap(), given);
    assert_eq!(names, [given]);
    assert_eq!(wrong, Vec::<String>::new());
}

/// Nothing of a refused archive becomes an image.
#[tokio::test]
#[serial]
async fn a_refused_archive_leaves_no_image() {
    let Some((docker, architecture)) = daemon().await else {
        return;
    };
    let made = Made::new(&docker);
    let carried = format!("temps-test-{}/base:1", made.marker);
    let given = format!("temps.internal/test-{}/upload:immutable", made.marker);
    let mut archive = archive_called(&carried, &architecture);
    // Instead of the end, a second `manifest.json`.
    archive.truncate(archive.len() - 1024);
    let mut more = tar::Builder::new(archive);
    add(&mut more, "./manifest.json", b"[]");
    let archive = more.into_inner().unwrap();

    let refused = import_stream_into_docker(&docker, stream_of(archive), &given).await;
    let names = made.names().await;
    made.remove().await;

    match refused {
        Err(BuilderError::ImageArchive { image, source }) => {
            assert_eq!(image, given);
            assert!(source.is_the_archives_fault(), "{source}");
        }
        other => panic!("expected a refused archive, got {other:?}"),
    }
    assert_eq!(names, Vec::<String>::new());
}

/// A build that must ask the registry does not settle for what Docker has.
#[tokio::test]
#[serial]
async fn a_build_can_insist_on_the_registrys_base_images() {
    let Some((docker, architecture)) = daemon().await else {
        return;
    };
    let made = Made::new(&docker);
    let base = format!("127.0.0.1:1/temps-test-{}/base:1", made.marker);
    let result = format!("temps-test-{}/result:1", made.marker);
    import_stream_into_docker(
        &docker,
        stream_of(archive_called(&base, &architecture)),
        &base,
    )
    .await
    .unwrap();

    let mut wrong = Vec::new();
    for buildkit in [true, false] {
        for dockerfile in uses(&base) {
            for pull in [true, false] {
                let built = made.build(buildkit, &dockerfile, &result, pull).await;
                if built.is_ok() == pull {
                    wrong.push(format!(
                        "buildkit={buildkit} pull={pull} {dockerfile:?} gave {built:?}"
                    ));
                }
            }
        }
    }
    made.remove().await;
    assert_eq!(wrong, Vec::<String>::new());
}
