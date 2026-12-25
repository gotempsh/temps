// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Upload an object of unknown size to S3 without holding it in memory or on
//! disk: one part is buffered at a time, whatever the object's size.

use std::future::Future;

use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use bytes::Bytes;
use tokio::sync::mpsc::Receiver;
use tracing::warn;

/// Size of one uploaded part unless an upload sets its own, and so the memory
/// it buffers. S3 allows 10,000 parts, so an object may reach 156 GiB.
pub const PART_SIZE: usize = 16 * 1024 * 1024;
pub(super) const MAX_PARTS: i32 = 10_000;

/// Why an object could not be uploaded.
#[derive(Debug, thiserror::Error)]
#[error("service '{service}': uploading '{bucket}/{key}' failed: {reason}")]
pub struct MultipartUploadError {
    pub service: String,
    pub bucket: String,
    pub key: String,
    pub reason: String,
}

/// Why [`upload_produced`] stored no object.
#[derive(Debug)]
pub enum ProducedUploadError<E> {
    /// Producing the bytes failed.
    Produce(E),
    /// Storing them failed.
    Upload(MultipartUploadError),
}

/// The object an upload writes.
#[derive(Debug, Clone, Copy)]
pub struct UploadTarget<'a> {
    pub bucket: &'a str,
    pub key: &'a str,
    /// The service the object belongs to, for errors.
    pub service: &'a str,
    pub content_type: &'a str,
}

/// Store the chunks `produce` sends to `chunks` as one object, and return what
/// `produce` returned. An object that fits one part is a single PUT, a larger
/// one a multipart upload.
///
/// The object is only completed once `produce` succeeded and closed the
/// channel, so a source that fails half-way never leaves a truncated object.
///
/// `part_size` is the memory the upload buffers, and a 10,000th of the largest
/// object it can store. Every part but the last has it: some stores
/// (Cloudflare R2) reject an upload whose parts differ. It is asked again until
/// the first part is full, so `produce` may still learn how much is coming.
pub async fn upload_produced<T, E>(
    client: &aws_sdk_s3::Client,
    target: UploadTarget<'_>,
    part_size: impl Fn() -> usize,
    mut chunks: Receiver<Bytes>,
    produce: impl Future<Output = Result<T, E>>,
) -> Result<T, ProducedUploadError<E>> {
    // Owns the receiver: when an upload fails it is dropped with this block,
    // which ends the producer instead of leaving it blocked on a full channel.
    let store = async move {
        let mut first_part: Vec<u8> = Vec::new();
        let mut upload: Option<MultipartUpload> = None;
        while let Some(chunk) = chunks.recv().await {
            let open = match upload.as_mut() {
                Some(open) => open,
                None => {
                    let part_size = part_size();
                    // Multipart only once the object is known not to fit one part.
                    if first_part.len() + chunk.len() <= part_size {
                        first_part.extend_from_slice(&chunk);
                        continue;
                    }
                    let mut open = MultipartUpload::start_in(
                        client.clone(),
                        target.bucket,
                        target.key,
                        target.service,
                        target.content_type,
                    )
                    .await?;
                    open.part_size = part_size;
                    open.total = first_part.len() as u64;
                    open.buffer = std::mem::take(&mut first_part);
                    upload.insert(open)
                }
            };
            if let Err(error) = open.write(&chunk).await {
                // Ends the producer before the abort, however slow that is.
                drop(chunks);
                open.abort().await;
                return Err(error);
            }
        }
        Ok((upload, first_part))
    };
    let (produced, stored) = tokio::join!(produce, store);
    let (upload, first_part) = stored.map_err(ProducedUploadError::Upload)?;
    let produced = match produced {
        Ok(produced) => produced,
        Err(error) => {
            if let Some(mut upload) = upload {
                upload.abort().await;
            }
            return Err(ProducedUploadError::Produce(error));
        }
    };
    match upload {
        Some(upload) => {
            upload.finish().await.map_err(ProducedUploadError::Upload)?;
        }
        None => {
            client
                .put_object()
                .bucket(target.bucket)
                .key(target.key)
                .content_type(target.content_type)
                .body(ByteStream::from(first_part))
                .send()
                .await
                .map_err(|error| {
                    ProducedUploadError::Upload(MultipartUploadError {
                        service: target.service.to_string(),
                        bucket: target.bucket.to_string(),
                        key: target.key.to_string(),
                        reason: aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
                    })
                })?;
        }
    }
    Ok(produced)
}

/// An S3 multipart upload fed one buffered part at a time. Aborted when
/// dropped before it completed, so a cancelled upload leaves no parts behind.
pub struct MultipartUpload {
    client: aws_sdk_s3::Client,
    bucket: String,
    key: String,
    service: String,
    upload_id: Option<String>,
    parts: Vec<CompletedPart>,
    buffer: Vec<u8>,
    part_size: usize,
    total: u64,
}

impl MultipartUpload {
    /// Start an upload of `key` in `bucket`, stored as `content_type`.
    pub async fn start_in(
        client: aws_sdk_s3::Client,
        bucket: &str,
        key: &str,
        service: &str,
        content_type: &str,
    ) -> Result<Self, MultipartUploadError> {
        let created = client
            .create_multipart_upload()
            .bucket(bucket)
            .key(key)
            .content_type(content_type)
            .send()
            .await
            .map_err(|error| MultipartUploadError {
                service: service.to_string(),
                bucket: bucket.to_string(),
                key: key.to_string(),
                reason: format!(
                    "starting the upload: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&error)
                ),
            })?;
        let upload_id = created.upload_id.ok_or_else(|| MultipartUploadError {
            service: service.to_string(),
            bucket: bucket.to_string(),
            key: key.to_string(),
            reason: "the storage returned no upload id".to_string(),
        })?;
        Ok(Self {
            client,
            bucket: bucket.to_string(),
            key: key.to_string(),
            service: service.to_string(),
            upload_id: Some(upload_id),
            parts: Vec::new(),
            buffer: Vec::new(),
            part_size: PART_SIZE,
            total: 0,
        })
    }

    fn error(&self, reason: String) -> MultipartUploadError {
        MultipartUploadError {
            service: self.service.clone(),
            bucket: self.bucket.clone(),
            key: self.key.clone(),
            reason,
        }
    }

    /// Bytes written so far.
    pub fn written(&self) -> u64 {
        self.total
    }

    /// Append `bytes`, uploading every part they fill. No part is larger than
    /// the upload's part size, whatever the size of `bytes`.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), MultipartUploadError> {
        self.total += bytes.len() as u64;
        let mut rest = bytes;
        while !rest.is_empty() {
            // One allocation per part, made after the previous part was sent
            // so two parts are never held at once.
            if self.buffer.capacity() == 0 {
                self.buffer.reserve_exact(self.part_size);
            }
            let room = self.part_size.saturating_sub(self.buffer.len());
            let (fits, left) = rest.split_at(room.min(rest.len()));
            self.buffer.extend_from_slice(fits);
            rest = left;
            if self.buffer.len() >= self.part_size {
                self.send_part().await?;
            }
        }
        Ok(())
    }

    async fn send_part(&mut self) -> Result<(), MultipartUploadError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let Some(upload_id) = self.upload_id.clone() else {
            return Err(self.error("the upload was already closed".to_string()));
        };
        let part_number = i32::try_from(self.parts.len() + 1).unwrap_or(i32::MAX);
        if part_number > MAX_PARTS {
            return Err(self.error(format!(
                "the object is larger than {MAX_PARTS} parts of {} bytes",
                self.part_size
            )));
        }
        let body = std::mem::take(&mut self.buffer);
        let sent = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(&self.key)
            .upload_id(upload_id)
            .part_number(part_number)
            .body(ByteStream::from(body))
            .send()
            .await
            .map_err(|error| {
                self.error(format!(
                    "uploading part {part_number}: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&error)
                ))
            })?;
        self.parts.push(
            CompletedPart::builder()
                .part_number(part_number)
                .set_e_tag(sent.e_tag)
                .build(),
        );
        Ok(())
    }

    /// Upload what is left and complete the object; returns its size.
    pub async fn finish(mut self) -> Result<u64, MultipartUploadError> {
        let result = self.complete().await;
        if result.is_err() {
            self.abort().await;
        }
        result
    }

    async fn complete(&mut self) -> Result<u64, MultipartUploadError> {
        self.send_part().await?;
        let Some(upload_id) = self.upload_id.clone() else {
            return Err(self.error("the upload was already closed".to_string()));
        };
        self.client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(&self.key)
            .upload_id(upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(self.parts.clone()))
                    .build(),
            )
            .send()
            .await
            .map_err(|error| {
                self.error(format!(
                    "completing the upload: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&error)
                ))
            })?;
        self.upload_id = None;
        Ok(self.total)
    }

    /// Discard the upload and the parts already stored.
    ///
    /// The upload stays open until the storage confirmed, so dropping this
    /// while the request is in flight, or after it failed, tries once more.
    pub async fn abort(&mut self) {
        let Some(upload_id) = self.upload_id.clone() else {
            return;
        };
        if abort_upload(&self.client, &self.bucket, &self.key, &upload_id).await {
            self.upload_id = None;
        }
    }
}

impl Drop for MultipartUpload {
    fn drop(&mut self) {
        let Some(upload_id) = self.upload_id.take() else {
            return;
        };
        let client = self.client.clone();
        let bucket = self.bucket.clone();
        let key = self.key.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                abort_upload(&client, &bucket, &key, &upload_id).await;
            });
        }
    }
}

/// Returns whether the storage confirmed the abort.
async fn abort_upload(
    client: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    upload_id: &str,
) -> bool {
    let aborted = client
        .abort_multipart_upload()
        .bucket(bucket)
        .key(key)
        .upload_id(upload_id)
        .send()
        .await;
    if let Err(error) = &aborted {
        warn!(
            bucket,
            key,
            error = %aws_sdk_s3::error::DisplayErrorContext(error),
            "aborting an unfinished upload failed; the bucket's lifecycle removes its parts"
        );
    }
    aborted.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Query, State};
    use axum::http::{Method, StatusCode};
    use axum::response::{IntoResponse, Response};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::{Arc, Mutex};

    /// What the S3 stub was asked to store.
    #[derive(Default)]
    struct Stub {
        puts: Vec<Vec<u8>>,
        parts: BTreeMap<i32, Vec<u8>>,
        completed: bool,
        aborts: usize,
        fail_parts: bool,
        /// The first abort request never gets an answer.
        hang_first_abort: bool,
    }
    type Shared = Arc<Mutex<Stub>>;

    async fn stub_handler(
        State(stub): State<Shared>,
        method: Method,
        Query(query): Query<HashMap<String, String>>,
        body: Bytes,
    ) -> Response {
        if method == Method::DELETE {
            let hang = {
                let mut stub = stub.lock().expect("stub");
                stub.aborts += 1;
                stub.hang_first_abort && stub.aborts == 1
            };
            if hang {
                std::future::pending::<()>().await;
            }
            return StatusCode::NO_CONTENT.into_response();
        }
        let mut stub = stub.lock().expect("stub");
        let xml = |body: &str| ([("content-type", "application/xml")], body.to_string());
        match (method, query.contains_key("uploads"), query.get("partNumber")) {
            (Method::POST, true, _) => xml(
                "<InitiateMultipartUploadResult><UploadId>u1</UploadId></InitiateMultipartUploadResult>",
            )
            .into_response(),
            (Method::PUT, _, Some(_)) if stub.fail_parts => StatusCode::FORBIDDEN.into_response(),
            (Method::PUT, _, Some(number)) => {
                stub.parts
                    .insert(number.parse().expect("part number"), body.to_vec());
                ([("etag", "\"e\"")], "").into_response()
            }
            (Method::PUT, _, None) => {
                stub.puts.push(body.to_vec());
                ([("etag", "\"e\"")], "").into_response()
            }
            (Method::POST, _, _) => {
                stub.completed = true;
                xml("<CompleteMultipartUploadResult><ETag>e</ETag></CompleteMultipartUploadResult>")
                    .into_response()
            }
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        }
    }

    async fn stub(fail_parts: bool) -> (aws_sdk_s3::Client, Shared) {
        let shared: Shared = Arc::new(Mutex::new(Stub {
            fail_parts,
            ..Default::default()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind S3 stub");
        let address = listener.local_addr().expect("stub address");
        let app = axum::Router::new()
            .route("/{bucket}/{*key}", axum::routing::any(stub_handler))
            .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
            .with_state(shared.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve stub") });
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .force_path_style(true)
            .endpoint_url(format!("http://{address}"))
            .request_checksum_calculation(
                aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired,
            )
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "test", "test", None, None, "test",
            ))
            .build();
        (aws_sdk_s3::Client::from_conf(config), shared)
    }

    const TARGET: UploadTarget<'static> = UploadTarget {
        bucket: "backups",
        key: "binlog/mysql-bin.000001.gz",
        service: "shop-db",
        content_type: "application/x-gzip",
    };

    /// Send `total` bytes in 1 MiB chunks, then end with `result`.
    async fn upload(
        client: &aws_sdk_s3::Client,
        total: usize,
        result: Result<(), &'static str>,
    ) -> Result<(), ProducedUploadError<&'static str>> {
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        upload_produced(client, TARGET, || PART_SIZE, rx, async move {
            let mut sent = 0;
            while sent < total {
                let size = (total - sent).min(1024 * 1024);
                let fill = u8::try_from(sent / (1024 * 1024)).expect("small test object");
                if tx.send(Bytes::from(vec![fill; size])).await.is_err() {
                    return Err("the upload stopped");
                }
                sent += size;
            }
            result
        })
        .await
    }

    #[tokio::test]
    async fn a_small_object_is_one_put() {
        let (client, stub) = stub(false).await;

        upload(&client, 3 * 1024 * 1024, Ok(()))
            .await
            .expect("stored");

        let stub = stub.lock().expect("stub");
        assert_eq!(stub.puts.len(), 1);
        assert_eq!(stub.puts[0].len(), 3 * 1024 * 1024);
        assert!(stub.parts.is_empty());
    }

    #[tokio::test]
    async fn a_large_object_is_uploaded_in_bounded_parts() {
        let (client, stub) = stub(false).await;
        let total = 2 * PART_SIZE + 5 * 1024 * 1024;

        upload(&client, total, Ok(())).await.expect("stored");

        let stub = stub.lock().expect("stub");
        assert!(stub.completed && stub.aborts == 0 && stub.puts.is_empty());
        let sizes: Vec<usize> = stub.parts.values().map(Vec::len).collect();
        assert_eq!(sizes, vec![PART_SIZE, PART_SIZE, 5 * 1024 * 1024]);
        let whole: Vec<u8> = stub.parts.values().flatten().copied().collect();
        assert!(whole
            .chunks(1024 * 1024)
            .enumerate()
            .all(|(index, chunk)| chunk.iter().all(|byte| usize::from(*byte) == index)));
    }

    #[tokio::test]
    async fn a_failed_source_stores_nothing() {
        for total in [1024 * 1024, PART_SIZE + 1024 * 1024] {
            let (client, stub) = stub(false).await;

            let error = upload(&client, total, Err("source broke"))
                .await
                .expect_err("the source failed");

            assert!(matches!(
                error,
                ProducedUploadError::Produce("source broke")
            ));
            let stub = stub.lock().expect("stub");
            assert!(stub.puts.is_empty() && !stub.completed);
            assert_eq!(stub.aborts, usize::from(total > PART_SIZE));
        }
    }

    #[tokio::test]
    async fn a_failed_upload_ends_the_source_and_is_aborted() {
        let (client, stub) = stub(true).await;

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            upload(&client, 4 * PART_SIZE, Ok(())),
        )
        .await
        .expect("the source must not block on a dead upload")
        .expect_err("the upload failed");

        let ProducedUploadError::Upload(error) = error else {
            panic!("the upload's own error is the one reported: {error:?}");
        };
        assert_eq!(error.service, "shop-db");
        assert_eq!(error.key, "binlog/mysql-bin.000001.gz");
        assert!(error.reason.contains("part 1"), "{}", error.reason);
        assert_eq!(stub.lock().expect("stub").aborts, 1);
    }

    #[tokio::test]
    async fn an_object_of_exactly_one_part_is_one_put() {
        for (total, puts, parts) in [(PART_SIZE, 1, 0), (PART_SIZE + 1, 0, 2)] {
            let (client, stub) = stub(false).await;

            upload(&client, total, Ok(())).await.expect("stored");

            let stub = stub.lock().expect("stub");
            assert_eq!((stub.puts.len(), stub.parts.len()), (puts, parts));
        }
    }

    #[tokio::test]
    async fn no_part_is_larger_than_the_limit_whatever_the_chunks() {
        let (client, stub) = stub(false).await;
        let (tx, rx) = tokio::sync::mpsc::channel(2);

        upload_produced(&client, TARGET, || PART_SIZE, rx, async move {
            for size in [PART_SIZE - 1, 64 * 1024, 2 * PART_SIZE + 3] {
                tx.send(Bytes::from(vec![1; size])).await.expect("sent");
            }
            Ok::<(), ()>(())
        })
        .await
        .expect("stored");

        let stub = stub.lock().expect("stub");
        let sizes: Vec<usize> = stub.parts.values().map(Vec::len).collect();
        assert_eq!(sizes, vec![PART_SIZE, PART_SIZE, PART_SIZE, 64 * 1024 + 2]);
    }

    #[tokio::test]
    async fn an_upload_may_set_its_own_part_size() {
        const SIZE: usize = 2 * PART_SIZE;
        for (total, puts, parts) in [
            (SIZE, vec![SIZE], vec![]),
            (2 * SIZE + 7, vec![], vec![SIZE, SIZE, 7]),
        ] {
            let (client, stub) = stub(false).await;
            let (tx, rx) = tokio::sync::mpsc::channel(2);

            upload_produced(&client, TARGET, || SIZE, rx, async move {
                let whole = Bytes::from(vec![1; total]);
                for start in (0..total).step_by(1024 * 1024) {
                    let end = total.min(start + 1024 * 1024);
                    tx.send(whole.slice(start..end)).await.expect("sent");
                }
                Ok::<(), ()>(())
            })
            .await
            .expect("stored");

            let stub = stub.lock().expect("stub");
            let put_sizes: Vec<usize> = stub.puts.iter().map(Vec::len).collect();
            let part_sizes: Vec<usize> = stub.parts.values().map(Vec::len).collect();
            assert_eq!((put_sizes, part_sizes), (puts, parts));
        }
    }

    /// A source may find out how much is coming while it already sends, but
    /// the parts of one upload never differ.
    #[tokio::test]
    async fn the_part_size_may_change_only_until_the_first_part_is_full() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const MIB: usize = 1024 * 1024;
        for (raised_after, part) in [(PART_SIZE / 2, 2 * PART_SIZE), (PART_SIZE + MIB, PART_SIZE)] {
            let (client, stub) = stub(false).await;
            let size = AtomicUsize::new(PART_SIZE);
            // Unbuffered, so at most one chunk is under way when it changes.
            let (tx, rx) = tokio::sync::mpsc::channel(1);

            upload_produced(&client, TARGET, || size.load(Ordering::SeqCst), rx, async {
                let tx = tx;
                for sent in (0..5 * PART_SIZE).step_by(MIB) {
                    if sent == raised_after + 2 * MIB {
                        size.store(2 * PART_SIZE, Ordering::SeqCst);
                    }
                    tx.send(Bytes::from(vec![1; MIB])).await.expect("sent");
                }
                Ok::<(), ()>(())
            })
            .await
            .expect("stored");

            let stub = stub.lock().expect("stub");
            let sizes: Vec<usize> = stub.parts.values().map(Vec::len).collect();
            let (last, whole) = sizes.split_last().expect("parts");
            assert!(whole.iter().all(|size| *size == part), "{sizes:?}");
            assert_eq!(whole.len() * part + last, 5 * PART_SIZE);
        }
    }

    /// The source ends as soon as the upload failed, not once the abort did,
    /// and an abort that was cancelled is tried again.
    #[tokio::test]
    async fn a_hanging_abort_neither_holds_the_source_nor_loses_the_upload() {
        let (client, stub) = stub(true).await;
        stub.lock().expect("stub").hang_first_abort = true;
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let (ended_tx, ended_rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            let _ = upload_produced(&client, TARGET, || PART_SIZE, rx, async move {
                while tx.send(Bytes::from(vec![1; 1024 * 1024])).await.is_ok() {}
                let _ = ended_tx.send(());
                Err::<(), ()>(())
            })
            .await;
        });

        let wait = std::time::Duration::from_secs(30);
        tokio::time::timeout(wait, ended_rx)
            .await
            .expect("the source must not wait for the abort")
            .expect("ended");
        while stub.lock().expect("stub").aborts == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        task.abort();
        let _ = task.await;
        tokio::time::timeout(wait, async {
            while stub.lock().expect("stub").aborts < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the cancelled abort must be tried again");
    }
}
