// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde_json::{json, Value};

use super::*;

const NAME: &str = "temps.internal/project-1/upload:immutable";

/// The entries of an archive, in order.
#[derive(Clone, Default)]
struct Archive(Vec<(String, tar::EntryType, Vec<u8>)>);

impl Archive {
    fn file(mut self, path: &str, content: impl AsRef<[u8]>) -> Self {
        self.0.push((
            path.to_string(),
            tar::EntryType::Regular,
            content.as_ref().to_vec(),
        ));
        self
    }

    fn json(self, path: &str, content: Value) -> Self {
        self.file(path, content.to_string())
    }

    fn entry(mut self, path: &str, kind: tar::EntryType, target: &str) -> Self {
        self.0
            .push((path.to_string(), kind, target.as_bytes().to_vec()));
        self
    }

    /// Written by hand, because the tar writer refuses some of these paths.
    fn bytes(&self) -> Vec<u8> {
        let mut archive = tar::Builder::new(Vec::new());
        for (path, kind, content) in &self.0 {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_mode(0o644);
            header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
            let content = if *kind == tar::EntryType::Regular {
                header.set_size(content.len() as u64);
                content.as_slice()
            } else {
                header.as_old_mut().linkname[..content.len()].copy_from_slice(content);
                header.set_size(0);
                &[]
            };
            header.set_cksum();
            archive.append(&header, content).unwrap();
        }
        archive.into_inner().unwrap()
    }
}

fn stream(bytes: Vec<u8>) -> ArchiveStream {
    let chunks: Vec<_> = bytes
        .chunks(1000)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    Box::pin(futures::stream::iter(chunks))
}

/// What Docker would receive, and why it ended early if it did.
async fn renamed(bytes: Vec<u8>) -> (Vec<u8>, Option<ImageArchiveError>) {
    let (mut archive, outcome) = under_one_name(stream(bytes), NAME).unwrap().into_parts();
    let mut received = Vec::new();
    let mut failed = false;
    while let Some(chunk) = archive.next().await {
        match chunk {
            Ok(chunk) => received.extend_from_slice(&chunk),
            Err(_) => failed = true,
        }
    }
    let error = outcome.error();
    assert_eq!(failed, error.is_some());
    (received, error)
}

async fn entries(archive: &Archive) -> Vec<(String, tar::EntryType, Vec<u8>)> {
    let (bytes, error) = renamed(archive.bytes()).await;
    assert!(error.is_none(), "{error:?}");
    let mut archive = tar::Archive::new(bytes.as_slice());
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let path = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
            let kind = entry.header().entry_type();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            if let Some(target) = entry.link_name_bytes() {
                content = target.into_owned();
            }
            (path, kind, content)
        })
        .collect()
}

async fn metadata_of(archive: &Archive, path: &str) -> Value {
    let entries = entries(archive).await;
    let found: Vec<_> = entries.iter().filter(|entry| entry.0 == path).collect();
    assert_eq!(found.len(), 1);
    serde_json::from_slice(&found[0].2).unwrap()
}

/// The refusal, after checking that Docker never gets a complete archive.
async fn refusal(archive: &Archive) -> ImageArchiveError {
    refusal_of_bytes(archive.bytes()).await
}

async fn refusal_of_bytes(bytes: Vec<u8>) -> ImageArchiveError {
    let (received, error) = renamed(bytes).await;
    assert!(
        !received.ends_with(&[0; 1024]),
        "a refused archive was completed"
    );
    error.expect("the archive must be refused")
}

fn docker_archive(images: Value) -> Archive {
    Archive::default()
        .file("layer.tar", "layer")
        .file("config.json", "{}")
        .json("manifest.json", images)
}

fn oci_archive(manifests: Value) -> Archive {
    Archive::default()
        .file("blobs/sha256/aa", "blob")
        .file("oci-layout", r#"{"imageLayoutVersion":"1.0.0"}"#)
        .json(
            "index.json",
            json!({"schemaVersion": 2, "manifests": manifests}),
        )
}

fn descriptor(digest: &str) -> Value {
    json!({
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "digest": digest,
        "size": 4,
        "platform": {"architecture": "arm64", "os": "linux", "variant": "v8"},
    })
}

fn with(mut value: Value, key: &str, content: Value) -> Value {
    value[key] = content;
    value
}

#[tokio::test]
async fn a_docker_archive_carries_only_the_given_name() {
    let sources = json!({"sha256:aa": {"mediaType": "layer", "digest": "sha256:aa", "size": 5}});
    for names in [
        json!({"RepoTags": ["node:22", "team/app:1"]}),
        json!({"repotags": ["node:22"]}),
        json!({"RepoTags": ["node:22"], "REPOTAGS": ["team/app:1"], "Parent": "x"}),
        json!({"RepoTags": null}),
        json!({}),
    ] {
        let mut image = names;
        image["Config"] = json!("config.json");
        image["Layers"] = json!(["layer.tar"]);
        image["LayerSources"] = sources.clone();
        assert_eq!(
            metadata_of(&docker_archive(json!([image])), "manifest.json").await,
            json!([{
                "Config": "config.json",
                "Layers": ["layer.tar"],
                "LayerSources": sources,
                "RepoTags": [NAME],
            }])
        );
    }
}

#[tokio::test]
async fn an_oci_archive_carries_only_the_given_name() {
    for annotations in [
        json!({"io.containerd.image.name": "docker.io/library/node:22"}),
        json!({"org.opencontainers.image.ref.name": "node:22"}),
        json!({"com.example.name": "node:22"}),
        Value::Null,
    ] {
        let image = with(descriptor("sha256:aa"), "annotations", annotations);
        let index = metadata_of(&oci_archive(json!([image])), "index.json").await;
        assert_eq!(
            index,
            json!({
                "schemaVersion": 2,
                "mediaType": "application/vnd.oci.image.index.v1+json",
                "manifests": [with(descriptor("sha256:aa"), "annotations", json!({
                    "io.containerd.image.name": NAME,
                    "org.opencontainers.image.ref.name": "immutable",
                }))],
            })
        );
    }
}

/// `docker save` writes both kinds of metadata.
#[tokio::test]
async fn every_kind_of_metadata_gets_the_name_and_the_rest_is_kept() {
    let mut archive = oci_archive(json!([descriptor("sha256:aa")]));
    archive.0.extend(
        docker_archive(json!([{"Config": "config.json", "Layers": ["layer.tar"]}]))
            .entry("old/", tar::EntryType::Directory, "")
            .file("old/VERSION", "1.0")
            .entry("old/layer.tar", tar::EntryType::Symlink, "../layer.tar")
            .entry("old/hard.tar", tar::EntryType::Link, "layer.tar")
            .json("repositories", json!({"node": {"22": "aa"}}))
            .0,
    );
    let entries = entries(&archive).await;
    let paths: Vec<_> = entries.iter().map(|entry| entry.0.as_str()).collect();
    assert_eq!(
        paths,
        [
            "blobs/sha256/aa",
            "oci-layout",
            "index.json",
            "layer.tar",
            "config.json",
            "manifest.json",
            "old/VERSION",
            "old/layer.tar",
            "old/hard.tar"
        ]
    );
    assert_eq!(entries[0].2, b"blob");
    assert_eq!(entries[1].2, br#"{"imageLayoutVersion":"1.0.0"}"#);
    assert_eq!(entries[7].1, tar::EntryType::Symlink);
    assert_eq!(entries[7].2, b"../layer.tar");
    assert_eq!(entries[8].1, tar::EntryType::Link);
    assert!(!entries
        .iter()
        .any(|entry| { String::from_utf8_lossy(&entry.2).contains("node") }));
}

#[tokio::test]
async fn metadata_is_found_however_its_path_is_spelled() {
    let images = json!([{"Config": "c", "Layers": [], "RepoTags": ["node:22"]}]);
    for path in [
        "./manifest.json",
        "x/../manifest.json",
        ".//x/./..//manifest.json",
    ] {
        let archive = Archive::default().json(path, images.clone());
        let image = metadata_of(&archive, "manifest.json").await;
        assert_eq!(image[0]["RepoTags"], json!([NAME]), "{path}");
    }
    for path in [
        "../manifest.json",
        "/../manifest.json",
        "x/../../a",
        "a\nb",
        ".",
    ] {
        let archive = docker_archive(images.clone()).file(path, "x");
        assert!(
            matches!(refusal(&archive).await, ImageArchiveError::Path { .. }),
            "{path}"
        );
    }
}

#[tokio::test]
async fn metadata_must_be_one_plain_file() {
    let images = json!([{"Config": "c", "RepoTags": ["node:22"]}]);
    let symlink = tar::EntryType::Symlink;
    let link = tar::EntryType::Link;
    let archive = docker_archive(images.clone());
    for (path, kind, target) in [
        ("manifest.json", symlink, "other.json"),
        ("manifest.json", link, "other.json"),
        ("x/../index.json", symlink, "other.json"),
        ("oci-layout", symlink, "other.json"),
        // Written through, these would change the metadata.
        ("other.json", link, "manifest.json"),
        ("d/other.json", symlink, "../manifest.json"),
        ("d", symlink, "."),
        ("out", symlink, "../../etc"),
        ("out", symlink, "/etc"),
        ("out", link, "../x"),
    ] {
        let archive = archive.clone().entry(path, kind, target);
        assert!(
            matches!(refusal(&archive).await, ImageArchiveError::Link { .. }),
            "{path} -> {target}"
        );
    }
    let below = archive
        .clone()
        .entry("d", symlink, "e")
        .file("d/f/g", "content");
    assert!(matches!(
        refusal(&below).await,
        ImageArchiveError::Link { path } if path == "d/f/g"
    ));
    for repeated in ["manifest.json", "./manifest.json"] {
        let archive = archive.clone().json(repeated, images.clone());
        assert!(matches!(
            refusal(&archive).await,
            ImageArchiveError::Repeated {
                path: "manifest.json"
            }
        ));
    }
    for kind in [
        tar::EntryType::Fifo,
        tar::EntryType::Char,
        tar::EntryType::GNUSparse,
    ] {
        let archive = archive.clone().entry("device", kind, "");
        assert!(refusal(&archive).await.is_the_archives_fault());
    }
}

#[tokio::test]
async fn an_archive_with_several_images_is_refused() {
    let one = json!({"Config": "a.json", "Layers": ["l"], "RepoTags": ["a:1"]});
    let other = json!({"Config": "b.json", "Layers": ["l"], "RepoTags": ["b:1"]});
    let error = refusal(&docker_archive(json!([one, other]))).await;
    assert!(matches!(error, ImageArchiveError::SeveralImages));
    assert!(error.to_string().contains("docker save app:1.2.3"));
    let error = refusal(&oci_archive(json!([
        descriptor("sha256:aa"),
        descriptor("sha256:bb")
    ])))
    .await;
    assert!(matches!(error, ImageArchiveError::SeveralImages));

    // One image with several names is listed once for each.
    let again = with(one.clone(), "RepoTags", json!(["a:2"]));
    let image = metadata_of(&docker_archive(json!([one, again])), "manifest.json").await;
    assert_eq!(image.as_array().unwrap().len(), 1);
    let attestation = with(
        descriptor("sha256:bb"),
        "annotations",
        json!({"vnd.docker.reference.type": "attestation-manifest"}),
    );
    let archive = oci_archive(json!([
        descriptor("sha256:aa"),
        descriptor("sha256:aa"),
        attestation
    ]));
    let index = metadata_of(&archive, "index.json").await;
    assert_eq!(index["manifests"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn an_archive_without_a_readable_image_is_refused() {
    for archive in [
        Archive::default(),
        Archive::default().json("repositories", json!({"node": {"22": "aa"}})),
        docker_archive(json!([])),
        oci_archive(Value::Null),
    ] {
        assert!(matches!(
            refusal(&archive).await,
            ImageArchiveError::NoImage
        ));
    }
    for content in [json!({}), json!([{"Layers": []}]), json!([{"config": "c"}])] {
        assert!(matches!(
            refusal(&docker_archive(content)).await,
            ImageArchiveError::Metadata {
                path: "manifest.json",
                ..
            }
        ));
    }
    let twice = Archive::default().file(
        "manifest.json",
        r#"[{"Config":"a","Config":"b","RepoTags":["node:22"]}]"#,
    );
    assert!(matches!(
        refusal(&twice).await,
        ImageArchiveError::Metadata { .. }
    ));
    let large =
        Archive::default().file("manifest.json", vec![b' '; MAX_METADATA_BYTES as usize + 1]);
    assert!(matches!(
        refusal(&large).await,
        ImageArchiveError::MetadataTooLarge { .. }
    ));
}

#[tokio::test]
async fn links_are_limited() {
    let mut archive = docker_archive(json!([{"Config": "c"}]));
    for link in 0..=MAX_LINKS {
        archive = archive.entry(&format!("l{link}"), tar::EntryType::Symlink, "layer.tar");
    }
    assert!(matches!(
        refusal(&archive).await,
        ImageArchiveError::TooManyLinks
    ));
}

/// The tar reader holds these records in memory, and compressed they are small.
#[tokio::test]
async fn the_headers_of_an_entry_are_limited() {
    let record = |kind: tar::EntryType, content: &[u8]| {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_path("record").unwrap();
        header.set_size(content.len() as u64);
        header.set_cksum();
        let mut archive = tar::Builder::new(Vec::new());
        archive.append(&header, content).unwrap();
        let mut bytes = archive.into_inner().unwrap();
        bytes.truncate(bytes.len() - 1024);
        bytes
    };
    let image = docker_archive(json!([{"Config": "c"}])).bytes();
    let large = vec![b'a'; MAX_METADATA_BYTES as usize + 1];
    for kind in [
        tar::EntryType::GNULongName,
        tar::EntryType::GNULongLink,
        tar::EntryType::XHeader,
    ] {
        let read = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = read.clone();
        let archive = [record(kind, &large), vec![0; 20_000_000]].concat();
        let source: ArchiveStream = Box::pin(stream(archive).inspect(move |chunk| {
            counter.fetch_add(
                chunk.as_ref().unwrap().len(),
                std::sync::atomic::Ordering::SeqCst,
            );
        }));
        let (stream, outcome) = under_one_name(source, NAME).unwrap().into_parts();
        assert!(stream.collect::<Vec<_>>().await.last().unwrap().is_err());
        let error = outcome.error().unwrap();
        assert!(
            matches!(error, ImageArchiveError::HeadersTooLarge),
            "{error:?}"
        );
        assert!(error.is_the_archives_fault());
        let read = read.load(std::sync::atomic::Ordering::SeqCst);
        assert!(read < 5 * 1024 * 1024, "{read} bytes were read");
    }

    // What an archive needs of them still works, for any number of entries.
    let comment = format!("900000 comment={}\n", "x".repeat(900_000 - 16));
    assert_eq!(comment.len(), 900_000);
    let records = record(tar::EntryType::XHeader, comment.as_bytes());
    let mut file = Archive::default().file("layer.tar", "layer").bytes();
    file.truncate(file.len() - 1024);
    let mut archive = Vec::new();
    for _ in 0..8 {
        archive.extend_from_slice(&records);
        archive.extend_from_slice(&file);
    }
    let (_, error) = renamed([archive, image].concat()).await;
    assert!(error.is_none(), "{error:?}");
}

#[tokio::test]
async fn paths_are_limited() {
    let long = |length: usize| {
        let mut archive = tar::Builder::new(Vec::new());
        for (path, content) in [
            ("x/".repeat(length / 2), &b"layer"[..]),
            ("manifest.json".to_string(), br#"[{"Config":"c"}]"#),
        ] {
            let path = path.trim_end_matches('/');
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            archive.append_data(&mut header, path, content).unwrap();
        }
        archive.into_inner().unwrap()
    };
    assert!(renamed(long(MAX_PATH_BYTES)).await.1.is_none());
    assert!(matches!(
        refusal_of_bytes(long(MAX_PATH_BYTES + 2)).await,
        ImageArchiveError::Path { .. }
    ));
}

#[tokio::test]
async fn compressed_archives_are_read_and_unknown_ones_refused() {
    let archive = docker_archive(json!([{"Config": "c", "RepoTags": ["node:22"]}])).bytes();
    let (plain, _) = renamed(archive.clone()).await;
    let gzip = |bytes: &[u8]| {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    };
    let (front, back) = archive.split_at(700);
    for compressed in [
        gzip(&archive),
        // As parallel compressors write it.
        [gzip(front), gzip(back)].concat(),
        zstd::encode_all(archive.as_slice(), 19).unwrap(),
    ] {
        let (received, error) = renamed(compressed.clone()).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(received, plain);
        let mut cut = compressed;
        cut.truncate(cut.len() - 3);
        assert!(refusal_of_bytes(cut).await.is_the_archives_fault());
    }
    for (start, format) in [(&b"BZh91AY"[..], "bzip2"), (b"\xfd7zXZ\0abc", "xz")] {
        let error = refusal_of_bytes(start.to_vec()).await;
        assert!(matches!(error, ImageArchiveError::Compression { format: f } if f == format));
    }
    for other in [&b""[..], b"image", &[7; 2000]] {
        assert!(refusal_of_bytes(other.to_vec())
            .await
            .is_the_archives_fault());
    }
}

#[tokio::test]
async fn an_archive_that_ends_early_is_refused() {
    let archive = Archive::default()
        .json("manifest.json", json!([{"Config": "c"}]))
        .file("layer.tar", vec![1; 5000])
        .bytes();
    let error = refusal_of_bytes(archive[..3000].to_vec()).await;
    assert!(error.is_the_archives_fault(), "{error:?}");
}

/// The sender may retry this one, unlike a refused archive.
#[tokio::test]
async fn a_failed_transfer_is_not_the_archives_fault() {
    let archive = docker_archive(json!([{"Config": "c"}])).bytes();
    for received in [100, 700, archive.len() - 600] {
        let start = Bytes::copy_from_slice(&archive[..received]);
        let source: ArchiveStream = Box::pin(futures::stream::iter([
            Ok(start),
            Err(io::Error::other("connection reset")),
        ]));
        let (stream, outcome) = under_one_name(source, NAME).unwrap().into_parts();
        assert!(stream.collect::<Vec<_>>().await.last().unwrap().is_err());
        let error = outcome.error().unwrap();
        assert!(matches!(error, ImageArchiveError::Receive(_)), "{error:?}");
        assert!(!error.is_the_archives_fault());
    }
}

/// A sender sees a broken connection when its last bytes are not read.
#[tokio::test]
async fn the_original_is_read_to_its_end() {
    let mut archive = docker_archive(json!([{"Config": "c"}])).bytes();
    archive.extend(vec![0; 300_000]);
    let unread = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(archive.len()));
    let counter = unread.clone();
    let source: ArchiveStream = Box::pin(stream(archive).inspect(move |chunk| {
        counter.fetch_sub(
            chunk.as_ref().unwrap().len(),
            std::sync::atomic::Ordering::SeqCst,
        );
    }));
    let (stream, outcome) = under_one_name(source, NAME).unwrap().into_parts();
    stream.collect::<Vec<_>>().await;
    assert!(outcome.error().is_none());
    assert_eq!(unread.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Nothing may stay behind when an import is given up, even while the sender
/// is silent.
#[tokio::test]
async fn the_original_is_released_when_the_import_is_dropped() {
    let held = std::sync::Arc::new(());
    let inside = held.clone();
    let source: ArchiveStream = Box::pin(futures::stream::pending().inspect(move |_| {
        let _ = &inside;
    }));
    let archive = under_one_name(source, NAME).unwrap();
    drop(archive);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while std::sync::Arc::strong_count(&held) > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the original is still held");
}

/// A slow Docker must slow the sender down instead of filling memory.
#[tokio::test]
async fn no_more_is_read_than_docker_takes() {
    const LAYER: usize = 64 * 1024 * 1024;
    let archive = docker_archive(json!([{"Config": "c"}])).file("big.tar", vec![1; LAYER]);
    let read = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = read.clone();
    let source: ArchiveStream = Box::pin(stream(archive.bytes()).inspect(move |chunk| {
        counter.fetch_add(
            chunk.as_ref().unwrap().len(),
            std::sync::atomic::Ordering::SeqCst,
        );
    }));
    let mut archive = under_one_name(source, NAME).unwrap().into_parts().0;
    archive.next().await.unwrap().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let read = read.load(std::sync::atomic::Ordering::SeqCst);
    assert!(read < 3 * 1024 * 1024, "{read} bytes were read ahead");
}

#[tokio::test]
async fn the_name_is_spelled_in_full() {
    let name = ImageName::new("team/app").unwrap();
    assert_eq!(name.full, "docker.io/team/app:latest");
    assert_eq!(name.tag, "latest");
    let digest = format!("app@sha256:{}", "a".repeat(64));
    assert!(matches!(
        under_one_name(stream(Vec::new()), &digest),
        Err(ImageArchiveError::NameWithDigest { .. })
    ));
    assert!(matches!(
        under_one_name(stream(Vec::new()), "Not A Name"),
        Err(ImageArchiveError::Name(_))
    ));
}
