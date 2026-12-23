// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stage an uploaded image tarball on disk as it arrives.
//!
//! A tarball may be 1 GiB, so it never passes through memory as a whole.

use std::path::Path;

use axum::extract::Multipart;
use axum::http::StatusCode;
use temps_core::problemdetails::{self, Problem};
use tokio::io::AsyncWriteExt;

/// A received tarball, deleted when dropped.
#[derive(Debug)]
pub(super) struct StagedImage {
    pub(super) file: tempfile::NamedTempFile,
    pub(super) size_bytes: u64,
    pub(super) filename: Option<String>,
}

/// Stream the tarball field (`file` or `image`) of `multipart` into a new file
/// in `directory`, refusing more than `max_bytes`. On any failure, and when the
/// request is dropped, the file is deleted.
pub(super) async fn stage_image_tarball(
    mut multipart: Multipart,
    directory: &Path,
    max_bytes: u64,
) -> Result<StagedImage, Problem> {
    let storage_failed = |action: &str, error: &dyn std::fmt::Display| {
        tracing::error!(directory = %directory.display(), %error, "Failed to {action}");
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("File Write Error")
            .with_detail(format!(
                "Failed to {action} in '{}': {error}",
                directory.display()
            ))
    };
    let mut staged: Option<StagedImage> = None;
    while let Some(mut field) = multipart.next_field().await.map_err(|error| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Multipart Error")
            .with_detail(error.to_string())
    })? {
        if !matches!(field.name(), Some("file" | "image")) {
            continue;
        }
        if staged.is_some() {
            return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Duplicate File")
                .with_detail("Only one image tarball may be uploaded per request"));
        }
        tokio::fs::create_dir_all(directory)
            .await
            .map_err(|error| storage_failed("create the image upload directory", &error))?;
        let file = tempfile::NamedTempFile::new_in(directory)
            .map_err(|error| storage_failed("create an image upload file", &error))?;
        let mut output = tokio::fs::File::from_std(
            file.reopen()
                .map_err(|error| storage_failed("open an image upload file", &error))?,
        );
        let filename = field.file_name().map(ToString::to_string);
        let mut size_bytes = 0_u64;
        while let Some(chunk) = field.chunk().await.map_err(|error| {
            problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("File Read Error")
                .with_detail(error.to_string())
        })? {
            size_bytes = size_bytes.saturating_add(chunk.len() as u64);
            if size_bytes > max_bytes {
                return Err(problemdetails::new(StatusCode::PAYLOAD_TOO_LARGE)
                    .with_title("Image Tarball Too Large")
                    .with_detail(format!(
                        "The image tarball exceeds the maximum of {max_bytes} bytes"
                    )));
            }
            output
                .write_all(&chunk)
                .await
                .map_err(|error| storage_failed("write the image tarball", &error))?;
        }
        output
            .flush()
            .await
            .map_err(|error| storage_failed("write the image tarball", &error))?;
        staged = Some(StagedImage {
            file,
            size_bytes,
            filename,
        });
    }
    staged.ok_or_else(|| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Missing File")
            .with_detail("No image tarball file was uploaded. Use field name 'file' or 'image'")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::{FromRequest, Request};

    const HEAD: &str = "--b\r\nContent-Disposition: form-data; name=\"NAME\"; \
                        filename=\"app.tar\"\r\n\r\n";

    async fn multipart(body: Body) -> Multipart {
        let mut request = Request::builder()
            .method("POST")
            .header("content-type", "multipart/form-data; boundary=b")
            .body(body)
            .expect("request");
        // Axum's default is 2 MiB; the route raises it.
        axum::extract::DefaultBodyLimit::disable().apply(&mut request);
        Multipart::from_request(request, &())
            .await
            .expect("multipart")
    }

    fn part(name: &str, content: &str) -> String {
        format!("{}{content}\r\n", HEAD.replace("NAME", name))
    }

    fn files_in(directory: &Path) -> usize {
        std::fs::read_dir(directory).map_or(0, Iterator::count)
    }

    #[tokio::test]
    async fn stages_either_field_name_and_ignores_others() {
        for name in ["file", "image"] {
            let dir = tempfile::tempdir().expect("dir");
            let uploads = dir.path().join("image-uploads");
            let body = format!("{}{}--b--\r\n", part("note", "hi"), part(name, "tarball"));

            let staged = stage_image_tarball(multipart(body.into()).await, &uploads, 100)
                .await
                .expect("staged");

            assert_eq!(staged.size_bytes, 7);
            assert_eq!(staged.filename.as_deref(), Some("app.tar"));
            assert_eq!(
                std::fs::read(staged.file.path()).expect("staged file"),
                b"tarball"
            );
            drop(staged);
            assert_eq!(files_in(&uploads), 0, "dropping it deletes the file");
        }
    }

    #[tokio::test]
    async fn refuses_missing_duplicate_and_oversized_tarballs_without_leaving_files() {
        let cases = [
            (part("note", "hi"), StatusCode::BAD_REQUEST, "Missing File"),
            (
                part("file", "a") + &part("image", "b"),
                StatusCode::BAD_REQUEST,
                "Duplicate File",
            ),
            (
                part("file", "12345678901"),
                StatusCode::PAYLOAD_TOO_LARGE,
                "Image Tarball Too Large",
            ),
        ];
        for (parts, status, title) in cases {
            let dir = tempfile::tempdir().expect("dir");
            let problem = stage_image_tarball(
                multipart(format!("{parts}--b--\r\n").into()).await,
                dir.path(),
                10,
            )
            .await
            .expect_err(title);

            assert_eq!(problem.status_code, status, "{title}");
            let body = serde_json::to_value(&problem.body).expect("body");
            assert_eq!(body["title"], title);
            assert_eq!(files_in(dir.path()), 0, "{title}");
        }
    }

    #[tokio::test]
    async fn an_interrupted_upload_leaves_no_file() {
        let dir = tempfile::tempdir().expect("dir");
        let body = HEAD.replace("NAME", "file") + "half of a tarb";

        let problem = stage_image_tarball(multipart(body.into()).await, dir.path(), 100)
            .await
            .expect_err("the body ended inside the file");

        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(files_in(dir.path()), 0);
    }

    /// The bytes reach the disk while the upload is still being sent, by a
    /// client sending as fast as it can: what it is ahead of the disk is what
    /// the server holds in memory, plus the socket's buffers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn writes_the_tarball_while_it_arrives() {
        const CHUNK: usize = 256 * 1024;
        const TOTAL: u64 = 128 * 1024 * 1024;
        const MAX_AHEAD: u64 = 24 * 1024 * 1024;
        let dir = tempfile::tempdir().expect("dir");
        let uploads = dir.path().to_path_buf();
        let app = axum::Router::new()
            .route(
                "/",
                axum::routing::post(move |multipart: Multipart| async move {
                    stage_image_tarball(multipart, &uploads, TOTAL)
                        .await
                        .map(|staged| staged.size_bytes.to_string())
                }),
            )
            .layer(axum::extract::DefaultBodyLimit::disable());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, app).await });

        let head = HEAD.replace("NAME", "file");
        let tail = "\r\n--b--\r\n";
        let length = head.len() as u64 + TOTAL + tail.len() as u64;
        let mut client = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        let request = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: multipart/form-data; boundary=b\r\n\
             Content-Length: {length}\r\n\r\n{head}"
        );
        client.write_all(request.as_bytes()).await.expect("head");
        let chunk = vec![7_u8; CHUNK];
        let mut sent = 0_u64;
        let mut furthest_ahead = 0_u64;
        while sent < TOTAL {
            client.write_all(&chunk).await.expect("chunk");
            sent += CHUNK as u64;
            let on_disk: u64 = std::fs::read_dir(dir.path())
                .expect("dir")
                .filter_map(|entry| entry.ok()?.metadata().ok())
                .map(|file| file.len())
                .sum();
            furthest_ahead = furthest_ahead.max(sent - on_disk);
        }
        client.write_all(tail.as_bytes()).await.expect("tail");
        let mut response = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut client, &mut response)
            .await
            .expect("response");

        assert!(response.ends_with(&TOTAL.to_string()), "{response}");
        assert!(
            furthest_ahead <= MAX_AHEAD,
            "the client was {furthest_ahead} bytes ahead of the disk"
        );
    }
}
