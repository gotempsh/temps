// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Responses under `/api/`, `/stream`, `/events`, `/logs` and `/webhook` are
//! compressed when they are complete documents and never when they may be a
//! stream. Read back from the bytes that went over the connection, through
//! Pingora's own connection loop and a real upstream socket.
//!
//! The stream tests run in lockstep: the upstream sends a chunk only after the
//! client has read the one before. A proxy that holds a chunk back never gets
//! the next one, so the test fails whatever the machine's speed.

use std::time::Duration;

use anyhow::Result;
use pingora_core::apps::ServerApp;
use pingora_core::protocols::http::compression::Algorithm;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::request_filter::order_tests::load_balancer_for_upstream;

const APP: &str = "app.example.test";
/// No app has this host, so the proxy answers it with the console.
const CONSOLE: &str = "console.example.test";
const BROWSER: &str = "Accept-Encoding: gzip, deflate, br, zstd\r\n";
/// Every kind of path whose name says the response may be a stream.
const STREAM_PATHS: [&str; 5] = [
    "/api/projects?per_page=100",
    "/v1/stream/records",
    "/events/recent",
    "/build/logs",
    "/webhook/deliveries",
];
const PATIENCE: Duration = Duration::from_secs(20);

/// About 100 KB of records that shrink.
fn json() -> Vec<u8> {
    let records: Vec<_> = (0..1_500u32)
        .map(|n| {
            format!(
                "{{\"id\":{n},\"name\":\"item-{:x}\",\"active\":{}}}",
                n.wrapping_mul(2_654_435_761),
                n % 2 == 0
            )
        })
        .collect();
    format!("[{}]", records.join(",")).into_bytes()
}

/// A complete response: `body` with its `Content-Length`.
fn complete(headers: &str, body: &[u8]) -> Vec<u8> {
    complete_with_status("200 OK", headers, body)
}

fn complete_with_status(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn chunk(data: &[u8]) -> Vec<u8> {
    let mut framed = format!("{:x}\r\n", data.len()).into_bytes();
    framed.extend_from_slice(data);
    framed.extend_from_slice(b"\r\n");
    framed
}

/// Accepts one connection, reads the request head and hands both over.
async fn accept_request(listener: &TcpListener) -> Result<(TcpStream, String)> {
    let (mut stream, _) = listener.accept().await?;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await?);
    }
    Ok((stream, String::from_utf8(head)?))
}

/// One client connection to a proxy whose app and console are `listener`.
struct Client {
    connection: DuplexStream,
    proxy: JoinHandle<()>,
    /// Bytes read from the connection and not consumed yet.
    unread: Vec<u8>,
}

impl Client {
    fn connect(listener: &TcpListener) -> Result<Self> {
        let lb = load_balancer_for_upstream(&listener.local_addr()?.to_string());
        let conf = std::sync::Arc::new(pingora_core::server::configuration::ServerConf::default());
        let service = std::sync::Arc::new(pingora_proxy::http_proxy(&conf, lb));
        // Small enough that a large body is written while the client reads it.
        let (connection, server) = tokio::io::duplex(16 * 1024);
        let proxy = tokio::spawn(async move {
            let (_keep_running, shutdown) = tokio::sync::watch::channel(false);
            service
                .process_new(
                    Box::new(server) as pingora_core::protocols::Stream,
                    &shutdown,
                )
                .await;
        });
        Ok(Self {
            connection,
            proxy,
            unread: Vec::new(),
        })
    }

    async fn send(&mut self, method: &str, host: &str, path: &str, headers: &str) -> Result<()> {
        self.connection
            .write_all(
                format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n").as_bytes(),
            )
            .await?;
        Ok(())
    }

    /// Reads until `done` finds the end of what it looks for, and takes that.
    async fn read_until(&mut self, done: impl Fn(&[u8]) -> Option<usize>) -> Result<Vec<u8>> {
        tokio::time::timeout(PATIENCE, async {
            loop {
                if let Some(end) = done(&self.unread) {
                    return Ok(self.unread.drain(..end).collect());
                }
                let mut buffer = [0u8; 4096];
                let read = self.connection.read(&mut buffer).await?;
                anyhow::ensure!(
                    read > 0,
                    "the connection closed after {:?}",
                    String::from_utf8_lossy(&self.unread)
                );
                self.unread.extend_from_slice(&buffer[..read]);
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the proxy held the bytes back"))?
    }

    async fn read_head(&mut self) -> Result<Head> {
        let head = self
            .read_until(|bytes| find(bytes, b"\r\n\r\n").map(|at| at + 4))
            .await?;
        Ok(Head(String::from_utf8(head)?))
    }

    /// Reads up to and including `expected`, which must arrive as it was sent.
    async fn read_through(&mut self, expected: &[u8]) -> Result<Vec<u8>> {
        self.read_until(|bytes| find(bytes, expected).map(|at| at + expected.len()))
            .await
    }

    /// Everything until the proxy closes the connection.
    async fn read_to_end(&mut self) -> Result<Vec<u8>> {
        let mut bytes = std::mem::take(&mut self.unread);
        tokio::time::timeout(PATIENCE, self.connection.read_to_end(&mut bytes)).await??;
        Ok(bytes)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

struct Head(String);

impl Head {
    /// Every value of a response header, joined as one list.
    fn header(&self, name: &str) -> Option<String> {
        let values: Vec<_> = self
            .0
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
}

struct Reply {
    head: Head,
    /// As received, after undoing the chunked framing.
    body: Vec<u8>,
}

impl Reply {
    fn decoded(&self) -> Result<Vec<u8>> {
        match self.head.header("content-encoding").as_deref() {
            None => Ok(self.body.clone()),
            // Both decoders fail on a stream that does not end.
            Some("zstd") => Ok(zstd::decode_all(self.body.as_slice())?),
            Some("gzip") => Ok(Algorithm::Gzip
                .decompressor(true)
                .expect("a gzip decoder")
                .encode(&self.body, true)
                .map_err(|error| anyhow::anyhow!("{error}"))?
                .to_vec()),
            Some(other) => anyhow::bail!("unexpected Content-Encoding {other}"),
        }
    }
}

/// The payload of a chunked body, or `None` when it has no last chunk.
fn dechunk(mut raw: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line = find(raw, b"\r\n")?;
        let size = usize::from_str_radix(std::str::from_utf8(&raw[..line]).ok()?, 16).ok()?;
        raw = &raw[line + 2..];
        if size == 0 {
            return (raw == b"\r\n").then_some(body);
        }
        body.extend_from_slice(raw.get(..size)?);
        raw = raw.get(size + 2..)?;
    }
}

/// One request through the proxy to an upstream that answers `response`.
async fn exchange(
    method: &str,
    host: &str,
    path: &str,
    headers: &str,
    response: Vec<u8>,
) -> Result<Reply> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut client = Client::connect(&listener)?;
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = accept_request(&listener).await?;
        stream.write_all(&response).await?;
        anyhow::Ok(())
    });
    let headers = format!("{headers}Connection: close\r\n");
    client.send(method, host, path, &headers).await?;
    let head = client.read_head().await?;
    let raw = client.read_to_end().await?;
    upstream.await??;
    let body = match head.header("transfer-encoding").as_deref() {
        Some("chunked") if method != "HEAD" => {
            dechunk(&raw).ok_or_else(|| anyhow::anyhow!("an unfinished body"))?
        }
        _ => raw,
    };
    Ok(Reply { head, body })
}

const JSON: &str = "Content-Type: application/json\r\n";

#[tokio::test]
async fn a_complete_json_document_is_compressed_on_every_path() -> Result<()> {
    let body = json();
    for host in [APP, CONSOLE] {
        for path in STREAM_PATHS.into_iter().chain(["/records"]) {
            for (accepts, encoding) in [(BROWSER, "zstd"), ("Accept-Encoding: gzip\r\n", "gzip")] {
                let case = format!("{host}{path} {encoding}");
                let reply = exchange("GET", host, path, accepts, complete(JSON, &body))
                    .await
                    .map_err(|error| anyhow::anyhow!("{case}: {error}"))?;
                let head = &reply.head;
                assert_eq!(
                    head.header("content-encoding").as_deref(),
                    Some(encoding),
                    "{case}: {}",
                    head.0
                );
                assert_eq!(head.header("content-length"), None, "{case}");
                assert_eq!(
                    head.header("transfer-encoding").as_deref(),
                    Some("chunked"),
                    "{case}"
                );
                assert!(head.varies_on_encoding(), "{case}: {}", head.0);
                assert!(reply.body.len() * 2 < body.len(), "{case}");
                assert_eq!(reply.decoded()?, body, "{case}");
            }
        }
    }
    Ok(())
}

/// Pingora never writes the end of a brotli stream. Browsers forgive that; the
/// HTTP clients that call an API may not, so they get gzip, or the document.
#[tokio::test]
async fn an_api_client_never_gets_an_unfinished_brotli_stream() -> Result<()> {
    let body = json();
    let reply = exchange(
        "GET",
        APP,
        "/api/items",
        "Accept-Encoding: gzip, deflate, br\r\n",
        complete(JSON, &body),
    )
    .await?;
    assert_eq!(
        reply.head.header("content-encoding").as_deref(),
        Some("gzip")
    );
    assert_eq!(reply.decoded()?, body);

    let reply = exchange(
        "GET",
        APP,
        "/api/items",
        "Accept-Encoding: br\r\n",
        complete(JSON, &body),
    )
    .await?;
    assert_eq!(reply.head.header("content-encoding"), None);
    assert!(reply.head.varies_on_encoding(), "{}", reply.head.0);
    assert_eq!(reply.body, body);
    Ok(())
}

/// What the client gets is what the upstream sent, with its length.
#[tokio::test]
async fn a_response_that_must_not_change_is_sent_as_it_is() -> Result<()> {
    let body = json();
    let gzipped = Algorithm::Gzip
        .compressor(6)
        .expect("a gzip encoder")
        .encode(&body, true)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let small = br#"{"status":"ok"}"#.repeat(60);
    assert!(small.len() < 1024);
    let cases: [(&str, &str, &str, &[u8]); 12] = [
        ("no Accept-Encoding", "", JSON, &body),
        (
            "encoding refused",
            "Accept-Encoding: gzip;q=0, identity\r\n",
            JSON,
            &body,
        ),
        ("under the threshold", BROWSER, JSON, &small),
        (
            "already encoded",
            BROWSER,
            "Content-Type: application/json\r\nContent-Encoding: gzip\r\n",
            &gzipped,
        ),
        (
            "an event stream",
            BROWSER,
            "Content-Type: text/event-stream; charset=utf-8\r\n",
            &body,
        ),
        (
            "a file download",
            BROWSER,
            "Content-Type: application/octet-stream\r\n",
            &body,
        ),
        ("a PDF", BROWSER, "Content-Type: application/pdf\r\n", &body),
        ("no type", BROWSER, "X-Kind: unknown\r\n", &body),
        (
            "a strong validator",
            BROWSER,
            "Content-Type: application/json\r\nETag: \"v7\"\r\n",
            &body,
        ),
        (
            "no-transform",
            BROWSER,
            "Content-Type: application/json\r\nCache-Control: private, no-transform\r\n",
            &body,
        ),
        (
            "a digest of the body",
            BROWSER,
            "Content-Type: application/json\r\nContent-Digest: sha-256=:AAAA:\r\n",
            &body,
        ),
        (
            "unbuffered on request",
            BROWSER,
            "Content-Type: application/json\r\nX-Accel-Buffering: no\r\n",
            &body,
        ),
    ];
    for (case, accepts, headers, sent) in cases {
        for host in [APP, CONSOLE] {
            let reply = exchange("GET", host, "/api/items", accepts, complete(headers, sent))
                .await
                .map_err(|error| anyhow::anyhow!("{case}: {error}"))?;
            let encoding = (case == "already encoded").then(|| "gzip".to_string());
            assert_eq!(
                reply.head.header("content-encoding"),
                encoding,
                "{case}: {}",
                reply.head.0
            );
            assert_eq!(
                reply.head.header("content-length"),
                Some(sent.len().to_string()),
                "{case}: {}",
                reply.head.0
            );
            assert_eq!(reply.body, sent, "{case}");
            if case == "a strong validator" {
                assert_eq!(reply.head.header("etag").as_deref(), Some("\"v7\""));
            }
        }
    }
    Ok(())
}

/// A shared cache must not hand the compressed document to a client that did
/// not ask for it, so the uncompressed one names `Accept-Encoding` too.
#[tokio::test]
async fn an_uncompressed_document_still_varies_on_accept_encoding() -> Result<()> {
    for accepts in ["", "Accept-Encoding: identity\r\n"] {
        let reply = exchange("GET", APP, "/api/items", accepts, complete(JSON, &json())).await?;
        assert!(reply.head.varies_on_encoding(), "{accepts}{}", reply.head.0);
    }
    Ok(())
}

#[tokio::test]
async fn part_of_a_document_is_sent_as_it_is() -> Result<()> {
    let part = json()[..8192].to_vec();
    let response = complete_with_status(
        "206 Partial Content",
        "Content-Type: text/plain\r\nContent-Range: bytes 0-8191/90000\r\n",
        &part,
    );
    let headers = format!("{BROWSER}Range: bytes=0-8191\r\n");
    let reply = exchange("GET", APP, "/api/logs/build.txt", &headers, response).await?;
    assert!(reply.head.0.starts_with("HTTP/1.1 206"), "{}", reply.head.0);
    assert_eq!(reply.head.header("content-encoding"), None);
    assert_eq!(reply.head.header("content-length").as_deref(), Some("8192"));
    assert_eq!(reply.body, part);
    Ok(())
}

#[tokio::test]
async fn head_keeps_the_length_of_the_document() -> Result<()> {
    let response =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 90000\r\n\r\n";
    let reply = exchange("HEAD", APP, "/api/items", BROWSER, response.to_vec()).await?;
    assert_eq!(reply.head.header("content-encoding"), None);
    assert_eq!(
        reply.head.header("content-length").as_deref(),
        Some("90000")
    );
    assert!(reply.body.is_empty());
    Ok(())
}

/// A client that asks for Markdown and gets JSON is served as before.
#[tokio::test]
async fn a_markdown_client_gets_the_json_as_it_is() -> Result<()> {
    let headers = format!("{BROWSER}Accept: text/markdown, */*\r\n");
    let reply = exchange("GET", APP, "/api/items", &headers, complete(JSON, &json())).await?;
    assert_eq!(reply.head.header("content-encoding"), None);
    assert_eq!(reply.body, json());
    Ok(())
}

/// Sends `chunks` of a response without a length, each only after the client
/// has read the one before.
async fn assert_delivered_in_lockstep(
    host: &str,
    path: &str,
    request_headers: &str,
    response_headers: &str,
    chunks: &[&str],
) -> Result<()> {
    let case = format!("{host}{path} {response_headers}");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut client = Client::connect(&listener)?;
    let (sender, mut receiver) = mpsc::channel::<Vec<u8>>(1);
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = accept_request(&listener).await?;
        while let Some(bytes) = receiver.recv().await {
            stream.write_all(&bytes).await?;
        }
        anyhow::Ok(())
    });
    client.send("GET", host, path, request_headers).await?;
    sender
        .send(
            format!("HTTP/1.1 200 OK\r\n{response_headers}Transfer-Encoding: chunked\r\n\r\n")
                .into_bytes(),
        )
        .await?;
    let head = client
        .read_head()
        .await
        .map_err(|error| anyhow::anyhow!("{case}: {error}"))?;
    assert_eq!(head.header("content-encoding"), None, "{case}: {}", head.0);
    assert_eq!(
        head.header("transfer-encoding").as_deref(),
        Some("chunked"),
        "{case}"
    );
    for (n, data) in chunks.iter().enumerate() {
        sender.send(chunk(data.as_bytes())).await?;
        client
            .read_through(data.as_bytes())
            .await
            .map_err(|error| anyhow::anyhow!("{case} chunk {n}: {error}"))?;
    }
    sender.send(b"0\r\n\r\n".to_vec()).await?;
    client
        .read_through(b"0\r\n\r\n")
        .await
        .map_err(|error| anyhow::anyhow!("{case} end: {error}"))?;
    drop(sender);
    upstream.await??;
    Ok(())
}

#[tokio::test]
async fn a_json_stream_reaches_the_client_chunk_by_chunk() -> Result<()> {
    let chunks = [
        "{\"step\":1,\"of\":3}\n",
        "{\"step\":2,\"of\":3}\n",
        "{\"step\":3,\"of\":3}\n",
    ];
    for host in [APP, CONSOLE] {
        for path in STREAM_PATHS {
            for content_type in ["application/json", "application/x-ndjson", "text/plain"] {
                assert_delivered_in_lockstep(
                    host,
                    path,
                    BROWSER,
                    &format!("Content-Type: {content_type}\r\n"),
                    &chunks,
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// The path says nothing and the client did not ask for `text/event-stream`
/// (a `fetch` of an AI answer does not): the response's type is enough.
#[tokio::test]
async fn an_event_stream_is_never_held_back_on_an_ordinary_path() -> Result<()> {
    let events = ["data: one\n\n", "data: two\n\n", "data: three\n\n"];
    for accept in ["", "Accept: text/markdown, */*\r\n"] {
        assert_delivered_in_lockstep(
            APP,
            "/chat",
            &format!("{BROWSER}{accept}"),
            "Content-Type: text/event-stream\r\n",
            &events,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_upgraded_connection_is_passed_through() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut client = Client::connect(&listener)?;
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = accept_request(&listener).await?;
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                  Connection: Upgrade\r\nSec-WebSocket-Accept: x\r\n\r\n",
            )
            .await?;
        let mut message = [0u8; 4];
        for _ in 0..3 {
            stream.read_exact(&mut message).await?;
            stream.write_all(&message).await?;
        }
        anyhow::Ok(())
    });
    let headers = format!(
        "{BROWSER}Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: eA==\r\nSec-WebSocket-Version: 13\r\n"
    );
    client.send("GET", APP, "/api/socket", &headers).await?;
    let head = client.read_head().await?;
    assert!(head.0.starts_with("HTTP/1.1 101"), "{}", head.0);
    assert_eq!(head.header("content-encoding"), None);
    for message in [b"ping", b"pong", b"done"] {
        client.connection.write_all(message).await?;
        assert_eq!(client.read_through(message).await?, message);
    }
    upstream.await??;
    Ok(())
}

/// What the client receives after the head when the upstream answers `response`
/// and goes away.
async fn receive_cut_short(accepts: &str, response: Vec<u8>) -> Result<(Head, Vec<u8>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut client = Client::connect(&listener)?;
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = accept_request(&listener).await?;
        stream.write_all(&response).await?;
        anyhow::Ok(())
    });
    client.send("GET", APP, "/api/items", accepts).await?;
    let head = client.read_head().await?;
    let raw = client.read_to_end().await?;
    upstream.await??;
    assert_eq!(find(&raw, b"<html"), None, "an error page inside the body");
    Ok((head, raw))
}

/// A compressed body no longer declares its length, so its end is all that
/// tells the client whether it is whole: a broken one must not have an end.
#[tokio::test]
async fn a_document_cut_short_is_not_delivered_as_a_whole_one() -> Result<()> {
    let mut response = complete(JSON, &json());
    response.truncate(response.len() / 2);
    let (head, raw) = receive_cut_short(BROWSER, response.clone()).await?;
    assert_eq!(head.header("content-encoding").as_deref(), Some("zstd"));
    assert!(
        dechunk(&raw).is_none(),
        "the body ended as if it were whole"
    );

    // Uncompressed, the client gets exactly the bytes there were.
    let (head, raw) = receive_cut_short("", response.clone()).await?;
    assert_eq!(
        head.header("content-length"),
        Some(json().len().to_string())
    );
    assert!(!raw.is_empty() && raw.len() < json().len());
    assert!(json().starts_with(&raw));

    // And a stream that breaks off is not finished for it either.
    let mut stream =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
            .to_vec();
    stream.extend_from_slice(&chunk(b"{\"step\":1}\n"));
    let (_, raw) = receive_cut_short(BROWSER, stream).await?;
    assert!(find(&raw, b"{\"step\":1}\n").is_some());
    assert!(
        dechunk(&raw).is_none(),
        "the stream ended as if it were whole"
    );
    Ok(())
}

/// A client that leaves while its response is being compressed takes the
/// proxy's side of both connections with it.
#[tokio::test]
async fn a_client_that_leaves_halfway_frees_the_connection() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut client = Client::connect(&listener)?;
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = accept_request(&listener).await?;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                  Content-Length: 1000000000\r\n\r\n",
            )
            .await?;
        let part = json();
        while stream.write_all(&part).await.is_ok() {}
        anyhow::Ok(())
    });
    client.send("GET", APP, "/api/items", BROWSER).await?;
    let head = client.read_head().await?;
    assert_eq!(head.header("content-encoding").as_deref(), Some("zstd"));
    let Client {
        connection, proxy, ..
    } = client;
    drop(connection);
    tokio::time::timeout(PATIENCE, proxy)
        .await
        .expect("the proxy kept serving a client that left")?;
    tokio::time::timeout(PATIENCE, upstream)
        .await
        .expect("the proxy kept reading from the upstream")??;
    Ok(())
}
