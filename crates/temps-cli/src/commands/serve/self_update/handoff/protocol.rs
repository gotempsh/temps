// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the two processes of a handoff say to each other (ADR-130 steps 3 to 6).
//!
//! Pingora's own upgrade socket carries the listening sockets and nothing
//! else, so the sequencing either side needs — "I am loaded and about to wait
//! for the sockets", "my other listeners are yours", "I have them" — travels
//! over a second unix socket in the same per-attempt directory.
//!
//! One newline-delimited JSON object per message, because both ends are the
//! same binary of two different versions: a tagged, self-describing frame
//! lets a successor that does not know a message skip it instead of
//! misreading the stream, and `Unknown` exists so an added message is not a
//! parse failure on the older side of the pair.

use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

/// Longest message either side will read. The protocol carries three fixed
/// shapes; anything larger is a desynchronised stream, not a message, and
/// must not be buffered.
const MAX_MESSAGE_BYTES: u64 = 8 * 1024;

/// A step of the handoff, named by the process that reached it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum HandoffMessage {
    /// Successor → predecessor: the new process has loaded (pools, plugins,
    /// routing tables) and is about to wait on the upgrade socket. The
    /// predecessor only triggers Pingora's graceful upgrade after this, so
    /// the socket transfer cannot time out waiting for a process that is
    /// still booting.
    ReadyForSockets {
        /// The successor's PID, so the predecessor notifies systemd about the
        /// process that actually holds the sockets rather than the one it
        /// spawned (they are the same today; stated explicitly so a future
        /// re-exec cannot silently strand the unit).
        pid: u32,
    },
    /// Predecessor → successor: every non-Pingora listener is closed and
    /// every background task is stopped, so the successor may bind them.
    ListenersReleased,
    /// Successor → predecessor: the released listeners are bound and the
    /// background tasks are running. The predecessor exits after this.
    Serving,
    /// A message this version does not know. Kept rather than refused so the
    /// older half of a mixed-version pair can skip it.
    #[serde(other)]
    Unknown,
}

/// One end of the handoff control connection.
pub(crate) struct HandoffChannel {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

impl HandoffChannel {
    fn new(stream: UnixStream) -> Self {
        let (reader, writer) = stream.into_split();
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }

    /// Bind `path` and wait for the other process to connect.
    ///
    /// The successor is the server: it creates the socket, which is also how
    /// the predecessor learns the successor got far enough to be worth
    /// handing sockets to. `path`'s directory carries the permissions — see
    /// [`super::HandoffPaths`].
    pub(crate) async fn accept_at(path: &Path) -> std::io::Result<Self> {
        // A path left by a killed attempt would make `bind` fail with
        // EADDRINUSE; nothing else may own this per-attempt path.
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        let (stream, _) = listener.accept().await?;
        Ok(Self::new(stream))
    }

    /// Connect to a socket the other process has already bound.
    pub(crate) async fn connect_to(path: &Path) -> std::io::Result<Self> {
        Ok(Self::new(UnixStream::connect(path).await?))
    }

    pub(crate) async fn send(&mut self, message: &HandoffMessage) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(message).map_err(std::io::Error::other)?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await
    }

    /// The next message, or `None` when the other process closed the
    /// connection — which is how a successor that died is detected.
    ///
    /// Messages this version does not know are skipped, so a newer peer
    /// cannot stall an older one.
    pub(crate) async fn recv(&mut self) -> std::io::Result<Option<HandoffMessage>> {
        loop {
            let mut line = String::new();
            let read = (&mut self.reader)
                .take(MAX_MESSAGE_BYTES)
                .read_line(&mut line)
                .await?;
            if read == 0 {
                return Ok(None);
            }
            if !line.ends_with('\n') {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("handoff message exceeded {MAX_MESSAGE_BYTES} bytes"),
                ));
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<HandoffMessage>(line) {
                Ok(HandoffMessage::Unknown) => continue,
                Ok(message) => return Ok(Some(message)),
                // Not fatal on its own: the peer is the same binary at
                // another version, and a frame this one cannot parse is one
                // it does not need. A step that never arrives is caught by
                // the caller's deadline instead.
                Err(_) => continue,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("temps-handoff-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create the test handoff directory");
        dir
    }

    #[test]
    fn every_message_names_its_event() {
        let ready = serde_json::to_string(&HandoffMessage::ReadyForSockets { pid: 4242 })
            .expect("serialize");
        assert_eq!(ready, r#"{"event":"ready_for_sockets","pid":4242}"#);
        assert_eq!(
            serde_json::to_string(&HandoffMessage::ListenersReleased).expect("serialize"),
            r#"{"event":"listeners_released"}"#
        );
        assert_eq!(
            serde_json::to_string(&HandoffMessage::Serving).expect("serialize"),
            r#"{"event":"serving"}"#
        );
    }

    #[test]
    fn a_message_from_a_newer_version_parses_as_unknown() {
        // Both ends are the same binary at two versions. An added step must
        // not read as one of the existing ones.
        let parsed: HandoffMessage =
            serde_json::from_str(r#"{"event":"quiesced_the_queue"}"#).expect("deserialize");
        assert_eq!(parsed, HandoffMessage::Unknown);
    }

    #[tokio::test]
    async fn the_two_sides_exchange_the_handoff_sequence() {
        let dir = temp_dir("sequence");
        let path = dir.join("control.sock");
        let server_path = path.clone();
        let server = tokio::spawn(async move {
            let mut channel = HandoffChannel::accept_at(&server_path)
                .await
                .expect("bind and accept");
            channel
                .send(&HandoffMessage::ReadyForSockets { pid: 7 })
                .await
                .expect("send ready");
            let released = channel.recv().await.expect("read").expect("a message");
            assert_eq!(released, HandoffMessage::ListenersReleased);
            channel
                .send(&HandoffMessage::Serving)
                .await
                .expect("send serving");
        });

        // The predecessor polls for the socket exactly as the real one does.
        let mut client = loop {
            match HandoffChannel::connect_to(&path).await {
                Ok(channel) => break channel,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        };
        assert_eq!(
            client.recv().await.expect("read").expect("a message"),
            HandoffMessage::ReadyForSockets { pid: 7 }
        );
        client
            .send(&HandoffMessage::ListenersReleased)
            .await
            .expect("send released");
        assert_eq!(
            client.recv().await.expect("read").expect("a message"),
            HandoffMessage::Serving
        );
        server.await.expect("the successor side completes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_closed_connection_reads_as_no_message() {
        // This is how a successor that exited is noticed: the predecessor
        // must see the end of the stream, not block until its deadline.
        let dir = temp_dir("closed");
        let path = dir.join("control.sock");
        let server_path = path.clone();
        let server = tokio::spawn(async move {
            let channel = HandoffChannel::accept_at(&server_path)
                .await
                .expect("bind and accept");
            drop(channel);
        });
        let mut client = loop {
            match HandoffChannel::connect_to(&path).await {
                Ok(channel) => break channel,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        };
        server.await.expect("the successor side completes");
        assert_eq!(client.recv().await.expect("read"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unparsable_frame_does_not_hide_the_message_after_it() {
        let dir = temp_dir("skip");
        let path = dir.join("control.sock");
        let server_path = path.clone();
        let server = tokio::spawn(async move {
            let mut channel = HandoffChannel::accept_at(&server_path)
                .await
                .expect("bind and accept");
            channel
                .writer
                .write_all(b"not json at all\n{\"event\":\"future_step\"}\n")
                .await
                .expect("write the frames a newer version might send");
            channel
                .send(&HandoffMessage::Serving)
                .await
                .expect("send serving");
        });
        let mut client = loop {
            match HandoffChannel::connect_to(&path).await {
                Ok(channel) => break channel,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        };
        assert_eq!(
            client.recv().await.expect("read").expect("a message"),
            HandoffMessage::Serving
        );
        server.await.expect("the successor side completes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_oversized_frame_is_refused_instead_of_buffered() {
        let dir = temp_dir("oversized");
        let path = dir.join("control.sock");
        let server_path = path.clone();
        let server = tokio::spawn(async move {
            let mut channel = HandoffChannel::accept_at(&server_path)
                .await
                .expect("bind and accept");
            let flood = vec![b'x'; (MAX_MESSAGE_BYTES as usize) + 64];
            let _ = channel.writer.write_all(&flood).await;
            // Held open: the reader must give up on the length, not on EOF.
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        });
        let mut client = loop {
            match HandoffChannel::connect_to(&path).await {
                Ok(channel) => break channel,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        };
        let error = client
            .recv()
            .await
            .expect_err("an oversized frame is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        server.await.expect("the successor side completes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_socket_left_by_a_killed_attempt_does_not_block_the_next_one() {
        let dir = temp_dir("stale");
        let path = dir.join("control.sock");
        // A previous attempt died with its socket still on disk.
        std::fs::write(&path, b"").expect("leave a stale socket path behind");
        let server_path = path.clone();
        let server = tokio::spawn(async move {
            HandoffChannel::accept_at(&server_path)
                .await
                .expect("bind over the stale path and accept")
        });
        let client = loop {
            match HandoffChannel::connect_to(&path).await {
                Ok(channel) => break channel,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        };
        drop(client);
        server.await.expect("the successor side completes");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
