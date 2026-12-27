// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Gives an image archive (`docker save`, or an OCI image layout) one name
//! before Docker loads it.
//!
//! `docker load` stores an image under every name its archive carries, and
//! all projects of a server share one image store. [`load_under_one_name`]
//! loads an archive under exactly the name the caller chose, and
//! [`under_one_name`] is the part of it that rewrites the archive.
//!
//! The archive is written anew rather than edited. Docker reads names from
//! more places than one (`RepoTags` in any letter case, `repositories`, two
//! kinds of annotation, a `manifest.json` that is a link or is spelled
//! `x/../manifest.json`), and not every version reads the same ones. So the
//! new archive has plain headers, one spelling per path, and metadata that
//! holds only the fields listed here. Layers and configurations are copied
//! byte for byte, which keeps the image's ID and digest.
//!
//! An index inside the archive that is itself content, listed by the top one,
//! is copied too: it is addressed by its digest, so changing it would change
//! the image. Docker takes no names from it.
//!
//! The archive is a stream on both sides. What is held in memory is the
//! metadata and the headers of an entry, limited to [`MAX_METADATA_BYTES`]
//! each, a few chunks, and the decompressor's window.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufWriter, Read, Write};
use std::pin::Pin;
use std::rc::Rc;

use bollard::Docker;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio_util::io::{StreamReader, SyncIoBridge};

use crate::image_reference::{canonical_image_reference, ImageReference, ImageReferenceError};

/// A tar archive on its way to or from Docker.
pub type ArchiveStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

/// Largest `manifest.json` or `index.json`, and most that may come between
/// the contents of two files. One image needs a few kilobytes.
pub const MAX_METADATA_BYTES: u64 = 4 * 1024 * 1024;

/// Most links in one archive. Each is remembered until the end; Docker wrote
/// at most one per layer, and an image has at most 127.
const MAX_LINKS: usize = 4096;

/// Longest path of an entry or a link, as in Linux.
const MAX_PATH_BYTES: usize = 4096;

/// Largest zstd window, as a power of two (32 MiB). Every level up to 19 stays
/// below it.
const MAX_ZSTD_WINDOW_LOG: u32 = 25;

const CHUNK_BYTES: usize = 256 * 1024;
const CHUNKS_IN_FLIGHT: usize = 4;

const DOCKER_MANIFEST: &str = "manifest.json";
const OCI_INDEX: &str = "index.json";
const OCI_LAYOUT: &str = "oci-layout";
/// Names only. Docker 1.9 and older wrote no `manifest.json` next to it.
const LEGACY_NAMES: &str = "repositories";

/// What Docker's containerd image store names an image after.
const IMAGE_NAME_ANNOTATION: &str = "io.containerd.image.name";
const REF_NAME_ANNOTATION: &str = "org.opencontainers.image.ref.name";
/// Marks a manifest that describes another one and is no image itself.
const ATTESTATION_ANNOTATION: &str = "vnd.docker.reference.type";

/// Why an archive cannot be given one name.
#[derive(Debug, thiserror::Error)]
pub enum ImageArchiveError {
    #[error("cannot import an image under this name: {0}")]
    Name(#[from] ImageReferenceError),
    #[error(
        "cannot import an image as '{name}': a name with a digest cannot be given to an image"
    )]
    NameWithDigest { name: String },
    #[error("the image archive could not be received: {0}")]
    Receive(#[source] io::Error),
    #[error(
        "the image archive is compressed with {format}, which is not supported. Send it \
         uncompressed, or compressed with gzip or zstd"
    )]
    Compression { format: &'static str },
    #[error("the image archive is not a complete tar archive: {0}")]
    Unreadable(#[source] io::Error),
    #[error("'{path}' in the image archive ends before its {size} bytes")]
    Truncated { path: String, size: u64 },
    #[error("the image archive has an entry whose path cannot be used: '{path}'")]
    Path { path: String },
    #[error("'{path}' in the image archive is a {kind}, which no image archive needs")]
    EntryKind { path: String, kind: String },
    #[error("'{path}' in the image archive is a link that cannot be followed safely")]
    Link { path: String },
    #[error("the image archive has more than {MAX_LINKS} links")]
    TooManyLinks,
    #[error("the image archive has more than one '{path}'")]
    Repeated { path: &'static str },
    #[error(
        "'{path}' in the image archive is {size} bytes, more than the {MAX_METADATA_BYTES} allowed"
    )]
    MetadataTooLarge { path: &'static str, size: u64 },
    #[error("an entry of the image archive has more than {MAX_METADATA_BYTES} bytes of headers")]
    HeadersTooLarge,
    #[error("'{path}' in the image archive cannot be read: {source}")]
    Metadata {
        path: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error(
        "the image archive holds more than one image. Save only the one to deploy, for \
         example with `docker save app:1.2.3`"
    )]
    SeveralImages,
    #[error(
        "the image archive holds no image: it has neither a 'manifest.json' nor an \
         'index.json' that lists one. Create it with `docker save`"
    )]
    NoImage,
    #[error("Docker could not load image '{name}': {source}")]
    Load {
        name: String,
        #[source]
        source: bollard::errors::Error,
    },
    #[error("Docker could not load image '{name}': {reason}")]
    Refused { name: String, reason: String },
    #[error("Docker did not load the image as '{name}' only; it reported: {reported:?}")]
    OtherNames { name: String, reported: Vec<String> },
    /// Whoever read the new archive stopped before its end.
    #[error("the import stopped before the image archive was read to its end")]
    Stopped,
}

impl ImageArchiveError {
    /// Whether the archive itself is at fault, so that sending the same one
    /// again gives the same answer.
    pub fn is_the_archives_fault(&self) -> bool {
        match self {
            Self::Name(_)
            | Self::NameWithDigest { .. }
            | Self::Receive(_)
            | Self::Load { .. }
            | Self::Refused { .. }
            | Self::OtherNames { .. }
            | Self::Stopped => false,
            Self::Compression { .. }
            | Self::Unreadable(_)
            | Self::Truncated { .. }
            | Self::Path { .. }
            | Self::EntryKind { .. }
            | Self::Link { .. }
            | Self::TooManyLinks
            | Self::Repeated { .. }
            | Self::MetadataTooLarge { .. }
            | Self::HeadersTooLarge
            | Self::Metadata { .. }
            | Self::SeveralImages
            | Self::NoImage => true,
        }
    }
}

/// Load the one image of `archive` into Docker as `name`, and under no other
/// name. Returns the full spelling of `name`.
///
/// `docker` needs a timeout that fits the archive: Docker may not answer
/// before it has unpacked the image.
pub async fn load_under_one_name(
    docker: &Docker,
    archive: ArchiveStream,
    name: &str,
) -> Result<String, ImageArchiveError> {
    let expected = ImageName::new(name)?.full;
    let (archive, outcome) = under_one_name(archive, name)?.into_parts();
    let mut progress = docker.import_image_stream(
        bollard::query_parameters::ImportImageOptionsBuilder::new()
            .quiet(true)
            .build(),
        archive,
        None,
    );
    let mut reported = Vec::new();
    let failure = loop {
        match progress.next().await {
            None => break None,
            Some(Err(source)) => {
                break Some(ImageArchiveError::Load {
                    name: expected.clone(),
                    source,
                })
            }
            Some(Ok(info)) => {
                if let Some(detail) = info.error_detail {
                    break Some(ImageArchiveError::Refused {
                        name: expected.clone(),
                        reason: detail
                            .message
                            .unwrap_or_else(|| "Docker gave no reason".to_string()),
                    });
                }
                // One message for each name, or for the ID of an image that
                // got none.
                if let Some(message) = info.stream {
                    reported.extend(
                        message
                            .lines()
                            .filter(|line| line.starts_with("Loaded image"))
                            .map(|line| line.trim().to_string()),
                    );
                }
            }
        }
    };
    // Why the archive ended early explains more than Docker's view of it.
    if let Some(error) = outcome.error() {
        if !matches!(error, ImageArchiveError::Stopped) {
            return Err(error);
        }
    }
    if let Some(failure) = failure {
        return Err(failure);
    }
    let as_expected = |line: &String| {
        line.strip_prefix("Loaded image: ")
            .is_some_and(|loaded| canonical_image_reference(loaded) == expected)
    };
    if reported.is_empty() || !reported.iter().all(as_expected) {
        return Err(ImageArchiveError::OtherNames {
            name: expected,
            reported,
        });
    }
    Ok(expected)
}

/// An archive being given one name.
pub struct RenamedArchive {
    /// The new archive. It ends with an error, and never with a complete
    /// archive, when the original cannot be used.
    pub stream: ArchiveStream,
    outcome: oneshot::Receiver<Result<(), ImageArchiveError>>,
}

impl RenamedArchive {
    /// Split into the stream and what tells why it failed. Docker's client
    /// reports a failed upload without its cause.
    pub fn into_parts(self) -> (ArchiveStream, RenameOutcome) {
        (self.stream, RenameOutcome(self.outcome))
    }
}

/// See [`RenamedArchive::into_parts`].
pub struct RenameOutcome(oneshot::Receiver<Result<(), ImageArchiveError>>);

impl RenameOutcome {
    /// Why the new archive ended early, if it did. Does not wait: it is known
    /// before the stream yields its error.
    pub fn error(mut self) -> Option<ImageArchiveError> {
        match self.0.try_recv() {
            Ok(Err(error)) => Some(error),
            Ok(Ok(())) | Err(_) => None,
        }
    }
}

/// `archive`, uncompressed, with `name` as the only name of its image.
///
/// `name` needs a repository and may leave out the tag, which is `latest`
/// then. An archive with several different images is refused: nothing says
/// which of them `name` is for.
///
/// Must be called within a Tokio runtime. The work runs on a blocking thread
/// that ends when the stream is dropped.
pub fn under_one_name(
    archive: ArchiveStream,
    name: &str,
) -> Result<RenamedArchive, ImageArchiveError> {
    let name = ImageName::new(name)?;
    let (chunks, received) = mpsc::channel::<io::Result<Bytes>>(CHUNKS_IN_FLIGHT);
    let (report, outcome) = oneshot::channel();
    // Without this, a dropped import would wait for an original that stalls.
    let dropped = chunks.clone();
    let archive = archive.take_until(Box::pin(async move { dropped.closed().await }));
    let source = SyncIoBridge::new(StreamReader::new(archive));
    tokio::task::spawn_blocking(move || {
        let result = rename(source, ChunkWriter(chunks.clone()), &name);
        let failure = result.as_ref().err().map(ToString::to_string);
        // The outcome first: whoever sees the stream fail can ask for it.
        drop(report.send(result));
        if let Some(failure) = failure {
            drop(chunks.blocking_send(Err(io::Error::other(failure))));
        }
    });
    Ok(RenamedArchive {
        stream: Box::pin(futures::stream::unfold(received, |mut received| async {
            received.recv().await.map(|chunk| (chunk, received))
        })),
        outcome,
    })
}

/// The one name, as each kind of metadata spells it.
struct ImageName {
    full: String,
    tag: String,
}

impl ImageName {
    fn new(name: &str) -> Result<Self, ImageArchiveError> {
        let reference = ImageReference::parse(name)?;
        if reference.digest().is_some() {
            return Err(ImageArchiveError::NameWithDigest {
                name: name.to_string(),
            });
        }
        Ok(Self {
            full: reference.pull_reference(),
            tag: reference.tag().unwrap_or("latest").to_string(),
        })
    }
}

/// Hands what is written to the stream's reader, waiting while it is behind.
struct ChunkWriter(mpsc::Sender<io::Result<Bytes>>);

impl Write for ChunkWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Ok(Bytes::copy_from_slice(data)))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Remembers that reading failed below the decompressor and the tar reader,
/// which both report it as their own problem.
struct Watched<R> {
    source: R,
    failed: Rc<Cell<bool>>,
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.source.read(buffer);
        if read
            .as_ref()
            .is_err_and(|error| error.kind() != io::ErrorKind::Interrupted)
        {
            self.failed.set(true);
        }
        read
    }
}

/// Limits what is read between the contents of two files. The tar reader keeps
/// long names and extended headers in memory, whatever their size, before it
/// hands out the entry they belong to.
struct Limited<R> {
    source: R,
    /// What may still be read; `None` while the content of a file is copied.
    left: Rc<Cell<Option<u64>>>,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(left) = self.left.get() else {
            return self.source.read(buffer);
        };
        if left == 0 && !buffer.is_empty() {
            return Err(io::Error::other("the headers are too large"));
        }
        let most = usize::try_from(left)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = self.source.read(&mut buffer[..most])?;
        self.left.set(Some(left - read as u64));
        Ok(read)
    }
}

/// Passes nothing on once the archive is refused: the tar writer completes the
/// archive when it is dropped, and Docker would load what is there.
struct UntilRefused<W> {
    target: W,
    refused: Rc<Cell<bool>>,
}

impl<W: Write> Write for UntilRefused<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.refused.get() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.target.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.target.flush()
    }
}

fn rename(
    source: impl Read,
    target: impl Write,
    name: &ImageName,
) -> Result<(), ImageArchiveError> {
    let failed = Rc::new(Cell::new(false));
    let read_error = |error: io::Error| {
        if failed.get() {
            ImageArchiveError::Receive(error)
        } else {
            ImageArchiveError::Unreadable(error)
        }
    };
    let source = decompressed(Watched {
        source,
        failed: failed.clone(),
    })
    .map_err(|error| match error {
        ImageArchiveError::Unreadable(error) => read_error(error),
        other => other,
    })?;
    let left = Rc::new(Cell::new(None));
    let mut original = tar::Archive::new(Limited {
        source,
        left: left.clone(),
    });
    let refused = Rc::new(Cell::new(false));
    let target = UntilRefused {
        target,
        refused: refused.clone(),
    };
    let mut renamed = Renamed {
        archive: tar::Builder::new(BufWriter::with_capacity(CHUNK_BYTES, target)),
        links: HashSet::new(),
        docker_manifest: false,
        oci_index: false,
    };
    let copied = renamed
        .copy_all(&mut original, &left, name, &read_error)
        .and_then(|()| {
            // Whoever sends the original waits for all of it to be read, and
            // the checksum of a compressed one is at its end.
            io::copy(&mut original.into_inner(), &mut io::sink()).map_err(read_error)
        });
    if let Err(error) = copied {
        refused.set(true);
        return Err(error);
    }
    renamed
        .archive
        .into_inner()
        .and_then(|mut target| target.flush())
        .map_err(|_| ImageArchiveError::Stopped)
}

/// `source` without its compression, which is told from its first bytes.
fn decompressed<'a>(mut source: impl Read + 'a) -> Result<Box<dyn Read + 'a>, ImageArchiveError> {
    let mut start = Vec::with_capacity(6);
    source
        .by_ref()
        .take(6)
        .read_to_end(&mut start)
        .map_err(ImageArchiveError::Unreadable)?;
    let refused = |format| Err(ImageArchiveError::Compression { format });
    let source = io::Cursor::new(start.clone()).chain(source);
    match start.as_slice() {
        [0x1f, 0x8b, ..] => Ok(Box::new(flate2::read::MultiGzDecoder::new(source))),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => {
            let mut decoder =
                zstd::stream::read::Decoder::new(source).map_err(ImageArchiveError::Unreadable)?;
            decoder
                .window_log_max(MAX_ZSTD_WINDOW_LOG)
                .map_err(ImageArchiveError::Unreadable)?;
            Ok(Box::new(decoder))
        }
        [b'B', b'Z', b'h', ..] => refused("bzip2"),
        [0xfd, b'7', b'z', b'X', b'Z', 0x00] => refused("xz"),
        _ => Ok(Box::new(source)),
    }
}

struct Renamed<W: Write> {
    archive: tar::Builder<BufWriter<W>>,
    /// The paths of the links written so far.
    links: HashSet<String>,
    docker_manifest: bool,
    oci_index: bool,
}

impl<W: Write> Renamed<W> {
    fn copy_all<R: Read>(
        &mut self,
        original: &mut tar::Archive<R>,
        left: &Cell<Option<u64>>,
        name: &ImageName,
        read_error: &impl Fn(io::Error) -> ImageArchiveError,
    ) -> Result<(), ImageArchiveError> {
        let mut entries = original.entries().map_err(read_error)?;
        loop {
            left.set(Some(MAX_METADATA_BYTES));
            let entry = entries.next().transpose();
            let used_up = left.replace(None) == Some(0);
            let entry = entry.map_err(|error| {
                if used_up {
                    ImageArchiveError::HeadersTooLarge
                } else {
                    read_error(error)
                }
            })?;
            let Some(entry) = entry else { break };
            self.copy(entry, name, read_error)?;
        }
        if self.docker_manifest || self.oci_index {
            Ok(())
        } else {
            Err(ImageArchiveError::NoImage)
        }
    }

    fn copy<R: Read>(
        &mut self,
        mut entry: tar::Entry<'_, R>,
        name: &ImageName,
        read_error: &impl Fn(io::Error) -> ImageArchiveError,
    ) -> Result<(), ImageArchiveError> {
        let kind = entry.header().entry_type();
        // Docker creates the directories that files need.
        if kind.is_dir() || kind.is_pax_global_extensions() {
            return Ok(());
        }
        let path = plain_path(&entry.path_bytes(), "")?;
        if path == LEGACY_NAMES {
            return Ok(());
        }
        self.refuse_below_a_link(&path)?;
        if kind.is_symlink() || kind.is_hard_link() {
            return self.copy_link(&entry, path, kind);
        }
        if !matches!(kind, tar::EntryType::Regular | tar::EntryType::Continuous) {
            return Err(ImageArchiveError::EntryKind {
                path,
                kind: format!("{kind:?}"),
            });
        }
        // A later entry replaces an earlier one, a link included.
        self.links.remove(&path);
        let size = entry.size();
        match path.as_str() {
            DOCKER_MANIFEST => {
                once(&mut self.docker_manifest, DOCKER_MANIFEST)?;
                let content = metadata(&mut entry, DOCKER_MANIFEST, size, read_error)?;
                self.write(&path, &docker_manifest(&content, name)?)
            }
            OCI_INDEX => {
                once(&mut self.oci_index, OCI_INDEX)?;
                let content = metadata(&mut entry, OCI_INDEX, size, read_error)?;
                self.write(&path, &oci_index(&content, name)?)
            }
            _ => self.copy_file(&path, size, entry, read_error),
        }
    }

    /// An entry below a link lands where the link points, which may be a place
    /// this archive's other entries say something else about.
    fn refuse_below_a_link(&self, path: &str) -> Result<(), ImageArchiveError> {
        let mut parent = path;
        while let Some((above, _)) = parent.rsplit_once('/') {
            if self.links.contains(above) {
                return Err(ImageArchiveError::Link {
                    path: path.to_string(),
                });
            }
            parent = above;
        }
        Ok(())
    }

    /// Older versions of Docker store a layer that several images share once
    /// and link to it.
    fn copy_link<R: Read>(
        &mut self,
        entry: &tar::Entry<'_, R>,
        path: String,
        kind: tar::EntryType,
    ) -> Result<(), ImageArchiveError> {
        let refused = || ImageArchiveError::Link { path: path.clone() };
        let target = entry.link_name_bytes().ok_or_else(refused)?;
        let base = match path.rsplit_once('/') {
            Some((directory, _)) if kind.is_symlink() => directory,
            _ => "",
        };
        if target.first() == Some(&b'/') {
            return Err(refused());
        }
        let points_to = plain_path(&target, base).map_err(|_| refused())?;
        if is_metadata(&path) || is_metadata(&points_to) {
            return Err(refused());
        }
        if self.links.len() >= MAX_LINKS {
            return Err(ImageArchiveError::TooManyLinks);
        }
        let mut header = plain_header(0);
        header.set_entry_type(kind);
        let target = std::str::from_utf8(&target).map_err(|_| refused())?;
        self.archive
            .append_link(&mut header, &path, target)
            .map_err(|_| ImageArchiveError::Stopped)?;
        self.links.insert(path);
        Ok(())
    }

    fn write(&mut self, path: &str, content: &[u8]) -> Result<(), ImageArchiveError> {
        self.archive
            .append_data(&mut plain_header(content.len() as u64), path, content)
            .map_err(|_| ImageArchiveError::Stopped)
    }

    fn copy_file<R: Read>(
        &mut self,
        path: &str,
        size: u64,
        entry: tar::Entry<'_, R>,
        read_error: &impl Fn(io::Error) -> ImageArchiveError,
    ) -> Result<(), ImageArchiveError> {
        // The tar writer does not tell a failed read from a failed write.
        let mut content = Counted {
            source: entry,
            read: 0,
            error: None,
        };
        let written = self
            .archive
            .append_data(&mut plain_header(size), path, &mut content);
        if let Some(error) = content.error {
            return Err(read_error(error));
        }
        written.map_err(|_| ImageArchiveError::Stopped)?;
        if content.read != size {
            return Err(ImageArchiveError::Truncated {
                path: path.to_string(),
                size,
            });
        }
        Ok(())
    }
}

struct Counted<R> {
    source: R,
    read: u64,
    error: Option<io::Error>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.source.read(buffer) {
            Ok(read) => {
                self.read += read as u64;
                Ok(read)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
            Err(error) => {
                let kind = error.kind();
                self.error = Some(error);
                Err(kind.into())
            }
        }
    }
}

fn plain_header(size: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(size);
    header
}

/// `path` relative to `base`, without `.`, `..`, or empty parts. One that
/// leaves the archive, or names its root, is refused.
fn plain_path(path: &[u8], base: &str) -> Result<String, ImageArchiveError> {
    let refused = || ImageArchiveError::Path {
        path: String::from_utf8_lossy(path)
            .chars()
            .take(200)
            .collect::<String>()
            .escape_debug()
            .to_string(),
    };
    let path = std::str::from_utf8(path).map_err(|_| refused())?;
    if path.len() > MAX_PATH_BYTES || path.chars().any(char::is_control) {
        return Err(refused());
    }
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop().ok_or_else(refused)?;
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(refused());
    }
    Ok(parts.join("/"))
}

fn is_metadata(path: &str) -> bool {
    [DOCKER_MANIFEST, OCI_INDEX, OCI_LAYOUT, LEGACY_NAMES].contains(&path)
}

fn once(seen: &mut bool, path: &'static str) -> Result<(), ImageArchiveError> {
    if std::mem::replace(seen, true) {
        return Err(ImageArchiveError::Repeated { path });
    }
    Ok(())
}

fn metadata(
    entry: &mut impl Read,
    path: &'static str,
    size: u64,
    read_error: &impl Fn(io::Error) -> ImageArchiveError,
) -> Result<Vec<u8>, ImageArchiveError> {
    if size > MAX_METADATA_BYTES {
        return Err(ImageArchiveError::MetadataTooLarge { path, size });
    }
    let mut content = Vec::new();
    entry
        .take(MAX_METADATA_BYTES)
        .read_to_end(&mut content)
        .map_err(read_error)?;
    if content.len() as u64 != size {
        return Err(ImageArchiveError::Truncated {
            path: path.to_string(),
            size,
        });
    }
    Ok(content)
}

/// What Docker needs from an entry of `manifest.json`.
#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
struct DockerImage {
    config: String,
    #[serde(default, deserialize_with = "null_is_empty")]
    layers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layer_sources: Option<serde_json::Value>,
    #[serde(default, skip_deserializing)]
    repo_tags: Vec<String>,
}

/// What Docker needs from an entry of `index.json`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct IndexEntry {
    media_type: String,
    digest: String,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    platform: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "null_is_empty")]
    annotations: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    #[serde(default, skip_deserializing)]
    schema_version: u8,
    #[serde(default, skip_deserializing)]
    media_type: &'static str,
    #[serde(default, deserialize_with = "null_is_empty")]
    manifests: Vec<IndexEntry>,
}

/// Go writes an empty list or map as `null`.
fn null_is_empty<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Option::<T>::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// The one image in `images`, which lists it once for each of its names.
fn only_one<T>(images: Vec<T>, same: impl Fn(&T, &T) -> bool) -> Result<T, ImageArchiveError> {
    let mut images = images.into_iter();
    let image = images.next().ok_or(ImageArchiveError::NoImage)?;
    if images.any(|other| !same(&image, &other)) {
        return Err(ImageArchiveError::SeveralImages);
    }
    Ok(image)
}

fn docker_manifest(content: &[u8], name: &ImageName) -> Result<Vec<u8>, ImageArchiveError> {
    let invalid = |source| ImageArchiveError::Metadata {
        path: DOCKER_MANIFEST,
        source,
    };
    let images: Vec<DockerImage> = serde_json::from_slice(content).map_err(invalid)?;
    let mut image = only_one(images, |a, b| a.config == b.config && a.layers == b.layers)?;
    image.repo_tags = vec![name.full.clone()];
    serde_json::to_vec(&[image]).map_err(invalid)
}

fn oci_index(content: &[u8], name: &ImageName) -> Result<Vec<u8>, ImageArchiveError> {
    let invalid = |source| ImageArchiveError::Metadata {
        path: OCI_INDEX,
        source,
    };
    let index: Index = serde_json::from_slice(content).map_err(invalid)?;
    let images = index
        .manifests
        .into_iter()
        .filter(|entry| !entry.annotations.contains_key(ATTESTATION_ANNOTATION))
        .collect();
    let mut image: IndexEntry = only_one(images, |a: &IndexEntry, b| a.digest == b.digest)?;
    image.annotations = BTreeMap::from([
        (IMAGE_NAME_ANNOTATION.to_string(), name.full.clone().into()),
        (REF_NAME_ANNOTATION.to_string(), name.tag.clone().into()),
    ]);
    serde_json::to_vec(&Index {
        schema_version: 2,
        media_type: "application/vnd.oci.image.index.v1+json",
        manifests: vec![image],
    })
    .map_err(invalid)
}

/// The bytes of a file as an [`ArchiveStream`].
pub fn file_stream(file: tokio::fs::File) -> ArchiveStream {
    Box::pin(
        tokio_util::codec::FramedRead::with_capacity(
            file,
            tokio_util::codec::BytesCodec::new(),
            64 * 1024,
        )
        .map(|chunk| chunk.map(bytes::BytesMut::freeze)),
    )
}

#[cfg(test)]
mod tests;
