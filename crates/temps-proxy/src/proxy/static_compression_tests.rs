// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! #2479: files of a static deployment are compressed for the client, read
//! back here from the bytes that went over the connection.

use std::sync::Arc;

use anyhow::Result;
use bytes::Bytes;
use pingora_core::protocols::http::compression::Algorithm;
use pingora_proxy::{ProxyHttp, Session};
use sea_orm::{DatabaseBackend, MockDatabase};
use temp_dir::TempDir;
use temps_file_store::fs_store::FsFileStore;
use temps_file_store::FileStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::request_filter::order_tests;
use super::static_serving::static_path_route_redirect_tests::load_balancer;
use super::LoadBalancer;

const STORED_DIR: &str = "projects/site/production/deploy-1";
const BROWSER: &str = "Accept-Encoding: gzip, deflate, br, zstd\r\n";

/// Where the proxy reads the file from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    Disk,
    ObjectStore,
    /// An asset of a container deployment kept in the blob store.
    Blobs,
}

struct Site {
    lb: LoadBalancer,
    source: Source,
    _data_dir: TempDir,
}

/// About 300 KB that shrinks, spanning several read chunks.
fn script() -> Vec<u8> {
    (0..10_000)
        .flat_map(|n| format!("export const value{n} = {};\n", n * 7).into_bytes())
        .collect()
}

/// A deployment holding `files`, served from `source`.
async fn site(source: Source, files: &[(&str, &[u8])]) -> Result<Site> {
    let data_dir = TempDir::new()?;
    let mut lb = load_balancer(data_dir.path())?;
    match source {
        Source::Disk => {
            for (name, body) in files {
                let path = data_dir.path().join("static").join(STORED_DIR).join(name);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, body)?;
            }
        }
        Source::ObjectStore => {
            let root = data_dir.path().join("objects");
            for (name, body) in files {
                let path = root.join(STORED_DIR).join(name);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, body)?;
            }
            lb = lb.with_static_object_store(Arc::new(FsFileStore::new(root)));
        }
        Source::Blobs => {
            let store = FsFileStore::new(data_dir.path().join("blobs"));
            let mut rows = Vec::new();
            for (name, body) in files {
                let content_hash = store.put_blob(Bytes::copy_from_slice(body)).await?;
                rows.push(vec![temps_entities::static_asset_cache::Model {
                    id: 1,
                    url_path: name.to_string(),
                    content_hash,
                    project_id: 1,
                    environment_id: 1,
                    deployment_id: 1,
                    size_bytes: body.len() as i64,
                    created_at: chrono::Utc::now(),
                }]);
            }
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(rows)
                .into_connection();
            lb.static_asset_lookup = Arc::new(
                crate::service::static_asset_lookup::StaticAssetLookup::new(Arc::new(db)),
            );
            lb = lb.with_file_store(Arc::new(store));
        }
    }
    Ok(Site {
        lb,
        source,
        _data_dir: data_dir,
    })
}

struct Reply {
    head: String,
    body: Vec<u8>,
}

impl Reply {
    /// Every value of a response header, joined as one list.
    fn header(&self, name: &str) -> Option<String> {
        let values: Vec<_> = self
            .head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_string())
            .collect();
        (!values.is_empty()).then(|| values.join(", "))
    }

    fn varies_on_encoding(&self) -> bool {
        self.header("vary")
            .is_some_and(|vary| vary.to_ascii_lowercase().contains("accept-encoding"))
    }

    /// The body as the client reads it, after undoing the chunked framing and
    /// the `Content-Encoding`.
    fn decoded(&self) -> Result<Vec<u8>> {
        let body = match self.header("transfer-encoding").as_deref() {
            Some("chunked") => dechunk(&self.body),
            _ => self.body.clone(),
        };
        let algorithm = match self.header("content-encoding").as_deref() {
            None => return Ok(body),
            Some("zstd") => return Ok(zstd::decode_all(body.as_slice())?),
            Some("gzip") => Algorithm::Gzip,
            Some(other) => anyhow::bail!("unexpected Content-Encoding {other}"),
        };
        let mut decoder = algorithm.decompressor(true).expect("a decoder");
        Ok(decoder
            .encode(&body, true)
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .to_vec())
    }
}

/// The payload of a chunked body, which must end with its last chunk.
fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let line = raw
            .windows(2)
            .position(|pair| pair == b"\r\n")
            .expect("a chunk size line");
        let size = std::str::from_utf8(&raw[..line])
            .ok()
            .and_then(|size| usize::from_str_radix(size, 16).ok())
            .expect("a chunk size");
        raw = &raw[line + 2..];
        if size == 0 {
            assert_eq!(raw, b"\r\n", "nothing follows the last chunk");
            return body;
        }
        body.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

impl Site {
    async fn get(&self, path: &str, headers: &str) -> Result<Reply> {
        self.request("GET", path, "HTTP/1.1", headers).await
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        version: &str,
        headers: &str,
    ) -> Result<Reply> {
        // Small enough that a large body is written while the client reads it.
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        client
            .write_all(
                format!("{method} {path} {version}\r\nHost: site.example.com\r\n{headers}\r\n")
                    .as_bytes(),
            )
            .await?;
        let read = async {
            let mut raw = Vec::new();
            client.read_to_end(&mut raw).await?;
            anyhow::Ok(raw)
        };
        let serve = async {
            let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
            assert!(session.read_request().await?, "request must parse");
            let mut ctx = self.lb.new_ctx();
            ctx.method = method.to_string();
            ctx.host = "site.example.com".to_string();
            ctx.path = path.to_string();
            if self.source == Source::Blobs {
                ctx.project = Some(Arc::new(order_tests::project(1)));
                ctx.environment = Some(Arc::new(order_tests::environment(1, 1)));
                ctx.deployment = Some(Arc::new(order_tests::deployment(1, 1, 1)));
                let served = self
                    .lb
                    .serve_asset_from_store(&mut session, &mut ctx, path, None)
                    .await?;
                assert!(served, "the blob must be found");
            } else {
                self.lb
                    .serve_static_target(&mut session, &mut ctx, STORED_DIR)
                    .await?;
            }
            anyhow::Ok(())
        };
        let (raw, served) = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            futures::future::join(read, serve),
        )
        .await?;
        served?;
        let raw = raw?;
        let end = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("a complete response head");
        Ok(Reply {
            head: String::from_utf8(raw[..end].to_vec())?,
            body: raw[end + 4..].to_vec(),
        })
    }
}

#[tokio::test]
async fn a_large_script_is_compressed_wherever_it_is_stored() -> Result<()> {
    let script = script();
    for source in [Source::Disk, Source::ObjectStore, Source::Blobs] {
        for (accepts, encoding) in [
            (BROWSER, "zstd"),
            ("Accept-Encoding: gzip, br\r\n", "gzip"),
            ("Accept-Encoding: gzip\r\n", "gzip"),
        ] {
            let site = site(source, &[("assets/app.js", &script)]).await?;
            let reply = site.get("/assets/app.js", accepts).await?;
            let context = format!("{source:?} {encoding}: {}", reply.head);
            assert!(reply.head.starts_with("HTTP/1.1 200"), "{context}");
            assert_eq!(
                reply.header("content-encoding").as_deref(),
                Some(encoding),
                "{context}"
            );
            assert!(reply.varies_on_encoding(), "{context}");
            // The length of the file is not the length of this body.
            assert_eq!(reply.header("content-length"), None, "{context}");
            // One tag for every encoding of the file, so it has to be weak.
            let etag = reply.header("etag").expect("an ETag");
            assert!(etag.starts_with("W/\""), "{context}");
            assert!(
                reply.body.len() * 2 < script.len(),
                "{context}: {} bytes",
                reply.body.len()
            );
            assert!(reply.decoded()? == script, "{context}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_client_that_accepts_no_encoding_gets_the_file_and_its_length() -> Result<()> {
    let script = script();
    let site = site(Source::Disk, &[("assets/app.js", &script)]).await?;
    for headers in [
        "",
        "Accept-Encoding: identity\r\n",
        "Accept-Encoding: gzip;q=0, deflate\r\n",
        // Pingora's brotli stream has no end (see `without_brotli`).
        "Accept-Encoding: br\r\n",
    ] {
        let reply = site.get("/assets/app.js", headers).await?;
        assert_eq!(reply.header("content-encoding"), None, "{}", reply.head);
        assert_eq!(
            reply.header("content-length"),
            Some(script.len().to_string())
        );
        // A shared cache must not hand this body to everyone, nor a
        // compressed one to this client.
        assert!(reply.varies_on_encoding(), "{}", reply.head);
        assert!(reply.body == script);
    }
    Ok(())
}

#[tokio::test]
async fn tiny_and_already_compressed_files_are_sent_as_they_are() -> Result<()> {
    let large = script();
    let files: [(&str, &[u8]); 7] = [
        ("small.css", b"body{margin:0}"),
        ("limit.css", &large[..1023]),
        ("photo.png", &large),
        ("font.woff2", &large),
        ("manual.pdf", &large),
        ("backup.zip", &large),
        ("app.js.gz", &large),
    ];
    let site = site(Source::Disk, &files).await?;
    for (name, body) in files {
        let reply = site.get(&format!("/{name}"), BROWSER).await?;
        assert_eq!(reply.header("content-encoding"), None, "{name}");
        assert_eq!(
            reply.header("content-length"),
            Some(body.len().to_string()),
            "{name}"
        );
        assert!(reply.body == body, "{name}");
        // Nobody gets another encoding of a file that is never compressed.
        assert_eq!(reply.varies_on_encoding(), name.ends_with(".css"), "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn head_describes_what_get_sends_without_a_body() -> Result<()> {
    let script = script();
    // Under 20 bytes Pingora never compresses; under 1 KiB only a client that
    // refuses an uncompressed body gets a compressed one.
    let files: [(&str, &[u8]); 3] = [
        ("assets/app.js", &script),
        ("tiny.css", b"body{margin:0}"),
        ("small.css", &script[..200]),
    ];
    const NO_IDENTITY: &str = "Accept-Encoding: gzip, identity;q=0\r\n";
    for source in [Source::Disk, Source::ObjectStore, Source::Blobs] {
        let site = site(source, &files).await?;
        for (file, _) in files {
            let path = format!("/{file}");
            for accepts in [BROWSER, "", NO_IDENTITY] {
                let get = site.get(&path, accepts).await?;
                let head = site.request("HEAD", &path, "HTTP/1.1", accepts).await?;
                for name in [
                    "content-type",
                    "content-encoding",
                    "content-length",
                    "etag",
                    "vary",
                    "cache-control",
                ] {
                    assert_eq!(
                        head.header(name),
                        get.header(name),
                        "{source:?} {file} {accepts:?} {name}"
                    );
                }
                assert!(head.body.is_empty(), "{source:?} {file}");
            }
        }
        let refused = site.get("/small.css", NO_IDENTITY).await?;
        assert_eq!(
            refused.header("content-encoding").as_deref(),
            Some("gzip"),
            "{source:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn the_tag_of_a_compressed_response_revalidates_it() -> Result<()> {
    let script = script();
    for source in [Source::Disk, Source::ObjectStore, Source::Blobs] {
        let site = site(source, &[("assets/app.js", &script)]).await?;
        let first = site.get("/assets/app.js", BROWSER).await?;
        let etag = first.header("etag").expect("an ETag");
        let second = site
            .get(
                "/assets/app.js",
                &format!("{BROWSER}If-None-Match: {etag}\r\n"),
            )
            .await?;
        assert!(
            second.head.starts_with("HTTP/1.1 304"),
            "{source:?}: {}",
            second.head
        );
        assert_eq!(second.header("etag"), Some(etag), "{source:?}");
        assert!(second.varies_on_encoding(), "{source:?}: {}", second.head);
        assert_eq!(second.header("content-encoding"), None, "{source:?}");
        assert!(second.body.is_empty(), "{source:?}");
    }
    Ok(())
}

/// Static files are answered in full. A client asking for a range needs the
/// file's own bytes and length, and an HTTP/1.0 client cannot read a body
/// without a length.
#[tokio::test]
async fn range_and_http10_requests_are_not_compressed() -> Result<()> {
    let script = script();
    let site = site(Source::Disk, &[("assets/app.js", &script)]).await?;
    for (version, headers) in [
        ("HTTP/1.1", format!("{BROWSER}Range: bytes=100-199\r\n")),
        ("HTTP/1.0", BROWSER.to_string()),
    ] {
        let reply = site
            .request("GET", "/assets/app.js", version, &headers)
            .await?;
        assert!(reply.head.contains(" 200 "), "{version}: {}", reply.head);
        assert_eq!(reply.header("content-encoding"), None, "{version}");
        assert_eq!(reply.header("content-range"), None, "{version}");
        assert_eq!(
            reply.header("content-length"),
            Some(script.len().to_string()),
            "{version}"
        );
        assert!(reply.body == script, "{version}");
    }
    Ok(())
}

#[tokio::test]
async fn the_deployments_own_404_page_is_compressed_too() -> Result<()> {
    let page = format!("<h1>Not here</h1>{}", "<p>Try again.</p>".repeat(200));
    let site = site(
        Source::Disk,
        &[("index.html", b"root"), ("404.html", page.as_bytes())],
    )
    .await?;
    let reply = site.get("/assets/missing.js", BROWSER).await?;
    assert!(reply.head.starts_with("HTTP/1.1 404"), "{}", reply.head);
    assert_eq!(reply.header("content-encoding").as_deref(), Some("zstd"));
    assert_eq!(reply.header("etag"), None);
    assert_eq!(reply.decoded()?, page.into_bytes());
    Ok(())
}
