// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Where one build's output goes: the build's log file, the deployment log
//! (through the log callback) and the server log. Every piece passes the
//! build's [`BuildLogRedactor`] first, so a secret build variable's value
//! reaches none of them.

use crate::build_log_redaction::{BuildLogRedactor, RedactingStream};
use crate::{BuilderError, LogCallback};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use tokio::io::AsyncWriteExt;
use tracing::debug;

/// One stream of chunked output: a BuildKit step's stdout or stderr (by
/// vertex digest and stream number), or the legacy builder's single stream.
pub(super) type StreamKey = (String, i64);

pub(super) struct BuildOutput {
    log_file: tokio::fs::File,
    callback: Option<LogCallback>,
    redactor: BuildLogRedactor,
    /// Streams holding back the start of a possible secret, at most one per
    /// step stream and one value's length each.
    streams: BTreeMap<StreamKey, RedactingStream>,
}

impl BuildOutput {
    pub(super) async fn open(
        log_path: &Path,
        callback: Option<LogCallback>,
        redactor: BuildLogRedactor,
    ) -> Result<Self, BuilderError> {
        let log_file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .await
            .map_err(BuilderError::IoError)?;
        Ok(Self {
            log_file,
            callback,
            redactor,
            streams: BTreeMap::new(),
        })
    }

    /// `text` masked, for a message logged to the server log or returned as
    /// an error.
    pub(super) fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.redactor.redact(text)
    }

    /// Output that arrives whole (a step name, an error line): masked and
    /// written as one deployment log entry.
    pub(super) async fn line(&mut self, text: &str) {
        let masked = self.redactor.redact(text).into_owned();
        self.emit(masked).await;
    }

    /// Several lines, one deployment log entry each (the step timing summary).
    pub(super) async fn lines(&mut self, text: &str) {
        let masked = self.redactor.redact(text).into_owned();
        let _ = self.log_file.write_all(masked.as_bytes()).await;
        if let Some(callback) = &self.callback {
            for line in masked.lines() {
                callback(format!("{line}\n")).await;
            }
        }
    }

    /// One chunk of a stream's output. A chunk ending in what may be the
    /// start of a secret holds that end back until the stream continues.
    pub(super) async fn chunk(&mut self, key: StreamKey, text: &str) {
        let released = if self.redactor.is_empty() {
            text.to_string()
        } else {
            let stream = self
                .streams
                .entry(key)
                .or_insert_with(|| self.redactor.stream());
            stream.push(text)
        };
        if !released.is_empty() {
            self.emit(released).await;
        }
    }

    /// Release whatever `key`'s stream holds back (its step finished).
    pub(super) async fn end_stream(&mut self, key: &StreamKey) {
        if let Some(mut stream) = self.streams.remove(key) {
            let rest = stream.finish();
            if !rest.is_empty() {
                self.emit(rest).await;
            }
        }
    }

    /// Release every stream's held-back output whose step is `vertex`.
    pub(super) async fn end_vertex(&mut self, vertex: &str) {
        let keys: Vec<StreamKey> = self
            .streams
            .keys()
            .filter(|(digest, _)| digest == vertex)
            .cloned()
            .collect();
        for key in keys {
            self.end_stream(&key).await;
        }
    }

    /// Release everything held back and flush the log file.
    pub(super) async fn finish(&mut self) {
        let keys: Vec<StreamKey> = self.streams.keys().cloned().collect();
        for key in keys {
            self.end_stream(&key).await;
        }
        let _ = self.log_file.flush().await;
    }

    async fn emit(&mut self, text: String) {
        let _ = self.log_file.write_all(text.as_bytes()).await;
        debug!("Build: {}", text.trim_end());
        if let Some(callback) = &self.callback {
            callback(text).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const SECRET: &str = "very-secret-build-value-42";

    fn recording_callback() -> (LogCallback, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let callback: LogCallback = Arc::new(move |line: String| {
            let sink = sink.clone();
            Box::pin(async move {
                sink.lock().expect("recording callback lock").push(line);
            })
        });
        (callback, lines)
    }

    #[tokio::test]
    async fn no_sink_receives_a_secret_from_a_step_name_or_split_output() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let log_path = dir.path().join("build.log");
        let (callback, lines) = recording_callback();
        let mut output =
            BuildOutput::open(&log_path, Some(callback), BuildLogRedactor::new([SECRET]))
                .await
                .expect("open the build output");

        output
            .line(&format!(
                "[DONE] [builder 2/2] RUN |1 MY_SECRET={SECRET} /bin/sh -c true\n"
            ))
            .await;
        let step = ("sha256:step".to_string(), 1);
        output
            .chunk(step.clone(), &format!("#5 printed {}", &SECRET[..9]))
            .await;
        output
            .chunk(("sha256:other".to_string(), 1), "interleaved line\n")
            .await;
        output
            .chunk(step.clone(), &format!("{}\n", &SECRET[9..]))
            .await;
        output
            .lines(&format!("Step timings:\n  RUN echo {SECRET}  1.2s\n"))
            .await;
        // A stream that ends on the start of the value releases it at the end.
        output.chunk(step, "tail very-sec").await;
        output.finish().await;

        let logged = lines.lock().expect("recording callback lock").join("");
        let file = std::fs::read_to_string(&log_path).expect("read the build log file");
        for (sink, text) in [("deployment log", &logged), ("log file", &file)] {
            assert!(!text.contains(SECRET), "{sink} leaked the secret: {text}");
            assert!(text.contains("MY_SECRET=***"), "{sink}: {text}");
            // Only the possible start of the value is held back; the other
            // step's line goes out meanwhile.
            assert!(
                text.contains("#5 printed interleaved line\n***\n"),
                "{sink}: {text}"
            );
            assert!(text.contains("RUN echo ***"), "{sink}: {text}");
            assert!(text.ends_with("tail very-sec"), "{sink}: {text}");
        }
    }
}
