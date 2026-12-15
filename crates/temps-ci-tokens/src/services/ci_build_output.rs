// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a CI runner says about a build, masked before it is stored.
//!
//! A runner sends its output in many requests, and the secret values to mask
//! are known only to the build's execution: they are never sent to the runner
//! and never stored with the build. [`BuildOutputs`] joins the two. The
//! execution registers the values, every log request of the build goes through
//! one [`RedactingStream`], and a value split between requests is masked like
//! one that arrives whole.
//!
//! Nothing is written unmasked. Output that arrives when the values are not
//! known (Temps restarted, or the build's execution already ended) is
//! withheld, and the build log says so once.
//!
//! Memory: one entry per executing build, removed when the execution ends. An
//! entry holds the build's secret values and at most one value's length of
//! pending output. A build has at most [`MAX_LOG_REQUESTS`] requests in hand,
//! each bounded by the handler's body limit.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use temps_deployer::build_log_redaction::{BuildLogRedactor, RedactingStream};
use temps_deployer::runner_protocol::{MAX_RUNNER_FAILURE_CHARS, MAX_RUNNER_LOG_LINE_CHARS};
use temps_deployment_logs::LogService;
use uuid::Uuid;

/// How many log requests of one build may be waiting or writing at once. A
/// runner sends one at a time.
const MAX_LOG_REQUESTS: usize = 8;

/// How many builds are remembered as already told that output was withheld.
const MAX_WITHHELD_BUILDS: usize = 64;

/// Stored instead of a runner's failure message that cannot be masked.
const WITHHELD_FAILURE: &str = "Build failed on the CI runner. Its error message was withheld because Temps no longer holds the secret values needed to mask it; see the provider run for details";

#[derive(thiserror::Error, Debug)]
pub(super) enum OutputError {
    #[error("more than {MAX_LOG_REQUESTS} log requests of this build are waiting")]
    TooManyRequests,
    #[error("cannot write the build log: {0}")]
    Write(#[from] std::io::Error),
    #[error("writing the build log stopped: {0}")]
    Stopped(#[from] tokio::task::JoinError),
}

/// The output of every executing CI build. Cloning shares the same builds.
#[derive(Clone, Default)]
pub(super) struct BuildOutputs(Arc<Mutex<Builds>>);

#[derive(Default)]
struct Builds {
    executing: HashMap<Uuid, Arc<BuildOutput>>,
    /// Builds whose log already says that output was withheld, oldest first.
    withheld: VecDeque<Uuid>,
}

struct BuildOutput {
    redactor: BuildLogRedactor,
    requests: Arc<AtomicUsize>,
    /// `None` once the output ended. Held while a request's output is written,
    /// so requests of one build are stored in order and never interleave.
    stream: Arc<tokio::sync::Mutex<Option<Stream>>>,
}

struct Stream {
    redacting: RedactingStream,
    /// Where the pending text goes: the log of the request it arrived with.
    log: Option<(Arc<LogService>, String)>,
}

/// How a build's output ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The runner sent all of it.
    Complete,
    /// The build failed, timed out or was cancelled; more may be missing.
    CutOff,
}

/// Counts a request against [`MAX_LOG_REQUESTS`] until it is dropped.
struct RequestSlot(Arc<AtomicUsize>);

impl RequestSlot {
    fn take(requests: &Arc<AtomicUsize>) -> Result<Self, OutputError> {
        let slot = Self(requests.clone());
        if requests.fetch_add(1, Ordering::AcqRel) >= MAX_LOG_REQUESTS {
            return Err(OutputError::TooManyRequests);
        }
        Ok(slot)
    }
}

impl Drop for RequestSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl BuildOutputs {
    /// Mask the output of build `id` with `redactor` until the returned guard
    /// ends or is dropped.
    pub(super) fn register(&self, id: Uuid, redactor: BuildLogRedactor) -> ExecutingBuild {
        let output = Arc::new(BuildOutput {
            stream: Arc::new(tokio::sync::Mutex::new(Some(Stream {
                redacting: redactor.stream(),
                log: None,
            }))),
            redactor,
            requests: Arc::default(),
        });
        self.builds().executing.insert(id, output.clone());
        ExecutingBuild {
            outputs: self.clone(),
            id,
            output: Some(output),
        }
    }

    /// Store one request's `lines`, masked, as one entry of `log_id`.
    ///
    /// The stream and the log move together, whatever happens to the request:
    /// a write that fails leaves the stream where it was, so sending the
    /// request again stores it as if the first attempt had not happened, and a
    /// write that began finishes even when the runner disconnects. A request
    /// that was stored but is sent again, because its response was lost, is
    /// stored twice; nothing in it says that it is the same one.
    pub(super) async fn append(
        &self,
        id: Uuid,
        log: &Arc<LogService>,
        log_id: &str,
        lines: Vec<String>,
    ) -> Result<(), OutputError> {
        let Some(output) = self.get(id) else {
            return self.withhold(id, log, log_id).await;
        };
        let slot = RequestSlot::take(&output.requests)?;
        // Taken before the write gets its own task, so requests keep the order
        // they arrived in.
        let mut stream = output.stream.clone().lock_owned().await;
        if stream.is_none() {
            drop(stream);
            return self.withhold(id, log, log_id).await;
        }
        let (log, log_id) = (log.clone(), log_id.to_string());
        tokio::spawn(async move {
            let _slot = slot;
            let Some(stream) = stream.as_mut() else {
                return Ok(());
            };
            let before = stream.redacting.clone();
            let text = mask_lines(&mut stream.redacting, &lines);
            stream.log = Some((log.clone(), log_id.clone()));
            if text.is_empty() {
                return Ok(());
            }
            if let Err(error) = log.log_info(&log_id, text).await {
                stream.redacting = before;
                return Err(error.into());
            }
            Ok(())
        })
        .await?
    }

    /// The failure message to store for a runner's `message`.
    pub(super) fn runner_failure(&self, id: Uuid, message: &str) -> String {
        match self.get(id) {
            Some(output) => mask_message(&output.redactor, message),
            None => {
                tracing::warn!(build_id = %id, "Withheld a CI runner's failure message: this process holds no masking state for the build");
                WITHHELD_FAILURE.to_string()
            }
        }
    }

    /// `message`, which Temps wrote but may quote the runner, with the build's
    /// secret values masked when they are known.
    pub(super) fn mask(&self, id: Uuid, message: &str) -> String {
        match self.get(id) {
            Some(output) => mask_message(&output.redactor, message),
            None => message.to_string(),
        }
    }

    /// Drop output that cannot be masked. The first time for a build, say so in
    /// its log and in the server log, without the output.
    async fn withhold(
        &self,
        id: Uuid,
        log: &Arc<LogService>,
        log_id: &str,
    ) -> Result<(), OutputError> {
        {
            let mut builds = self.builds();
            if builds.withheld.contains(&id) {
                return Ok(());
            }
            if builds.withheld.len() >= MAX_WITHHELD_BUILDS {
                builds.withheld.pop_front();
            }
            builds.withheld.push_back(id);
        }
        tracing::warn!(build_id = %id, log_id, "Withholding CI runner output: this process holds no masking state for the build, because it restarted or the build's execution ended");
        let notice = format!("CI build {id}: output from here on is withheld. Temps no longer holds the secret values needed to mask it, because this build ended or Temps restarted. Deploy again for a complete log.");
        if let Err(error) = log.log_warning(log_id, notice).await {
            // Not said yet: let the next request try.
            self.builds().withheld.retain(|told| *told != id);
            return Err(error.into());
        }
        Ok(())
    }

    fn get(&self, id: Uuid) -> Option<Arc<BuildOutput>> {
        self.builds().executing.get(&id).cloned()
    }

    fn builds(&self) -> std::sync::MutexGuard<'_, Builds> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl BuildOutput {
    /// Store what is still held back, and refuse any later output.
    async fn end(&self, id: Uuid, ending: Ending) {
        let Some(mut stream) = self.stream.lock().await.take() else {
            return;
        };
        let rest = match ending {
            Ending::Complete => stream.redacting.finish(),
            Ending::CutOff => stream.redacting.finish_cut_off(),
        };
        if let (false, Some((log, log_id))) = (rest.is_empty(), stream.log) {
            if let Err(error) = log.log_info(&log_id, rest).await {
                tracing::warn!(build_id = %id, log_id, %error, "Cannot write the end of a CI build's output");
            }
        }
    }
}

/// An executing build's output. However the execution ends, including by being
/// dropped when its deployment is cancelled, what is still held back is stored
/// once and the build's secret values are forgotten.
pub(super) struct ExecutingBuild {
    outputs: BuildOutputs,
    id: Uuid,
    output: Option<Arc<BuildOutput>>,
}

impl ExecutingBuild {
    /// The runner finished and sent all its output.
    pub(super) async fn complete(mut self) {
        // A task of its own, so cancelling the caller here cannot lose the end.
        if let Some(task) = self.end(Ending::Complete) {
            if let Err(error) = task.await {
                tracing::warn!(build_id = %self.id, %error, "Storing the end of a CI build's output stopped");
            }
        }
    }

    /// The build failed or ran out of time.
    pub(super) async fn cut_off(mut self) {
        if let Some(task) = self.end(Ending::CutOff) {
            if let Err(error) = task.await {
                tracing::warn!(build_id = %self.id, %error, "Storing the end of a CI build's output stopped");
            }
        }
    }

    fn end(&mut self, ending: Ending) -> Option<tokio::task::JoinHandle<()>> {
        let output = self.output.take()?;
        self.outputs.builds().executing.remove(&self.id);
        let id = self.id;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn(async move { output.end(id, ending).await }))
    }
}

impl Drop for ExecutingBuild {
    fn drop(&mut self) {
        self.end(Ending::CutOff);
    }
}

/// A request's output as one log entry, less an end that may be the start of a
/// value. The runner sends output in the pieces the build wrote it in, so a
/// value split between two pieces is masked too.
fn mask_lines(stream: &mut RedactingStream, lines: &[String]) -> String {
    let mut masked = Vec::with_capacity(lines.len());
    for line in lines {
        let mut text = stream.push(line);
        if line.chars().count() >= MAX_RUNNER_LOG_LINE_CHARS {
            text.push_str(&stream.may_be_cut());
        }
        // Held back whole: it comes out with the next piece.
        if !text.is_empty() || line.is_empty() {
            masked.push(text);
        }
    }
    masked.join("\n")
}

/// A failure message with every value masked, on one line. Masked before and
/// after control characters are removed: they can be part of a value, or split
/// one.
fn mask_message(redactor: &BuildLogRedactor, message: &str) -> String {
    let mut stream = redactor.stream();
    let mut masked = stream.push(message);
    masked.push_str(&if message.chars().count() >= MAX_RUNNER_FAILURE_CHARS {
        stream.finish_cut_off()
    } else {
        stream.finish()
    });
    let one_line: String = masked.chars().filter(|c| !c.is_control()).collect();
    redactor.redact(&one_line).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const SECRET: &str = "s3cr3t-value-0123456789";

    struct Build {
        outputs: BuildOutputs,
        id: Uuid,
        log: Arc<LogService>,
        _dir: tempfile::TempDir,
    }

    impl Build {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                outputs: BuildOutputs::default(),
                id: Uuid::new_v4(),
                log: Arc::new(LogService::new(dir.path().join("logs"))),
                _dir: dir,
            }
        }
        fn execute(&self) -> ExecutingBuild {
            self.outputs
                .register(self.id, BuildLogRedactor::new([SECRET]))
        }
        async fn send(&self, lines: &[&str]) -> Result<(), OutputError> {
            let lines = lines.iter().map(|line| line.to_string()).collect();
            self.outputs
                .append(self.id, &self.log, "build", lines)
                .await
        }
        async fn stored(&self) -> Vec<String> {
            self.log
                .get_structured_logs("build")
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|entry| entry.message)
                .collect()
        }
        /// Wait for output that a task of its own stores.
        async fn stored_after_drop(&self, entries: usize) -> Vec<String> {
            for _ in 0..500 {
                let stored = self.stored().await;
                if stored.len() >= entries {
                    return stored;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            self.stored().await
        }
    }

    #[tokio::test]
    async fn a_secret_split_across_two_requests_is_masked() {
        for split in 1..SECRET.len() {
            let build = Build::new();
            let executing = build.execute();
            build
                .send(&[&format!("value {}", &SECRET[..split])])
                .await
                .unwrap();
            build
                .send(&[&format!("{} end", &SECRET[split..])])
                .await
                .unwrap();
            executing.complete().await;
            assert_eq!(build.stored().await, ["value ", "*** end"], "at {split}");
        }
    }

    #[tokio::test]
    async fn a_secret_split_across_three_requests_is_masked() {
        let build = Build::new();
        let executing = build.execute();
        build.send(&["value ", &SECRET[..5]]).await.unwrap();
        build.send(&[&SECRET[5..12]]).await.unwrap();
        build.send(&[&SECRET[12..], "next"]).await.unwrap();
        executing.complete().await;
        assert_eq!(build.stored().await, ["value ", "***\nnext"]);
    }

    #[tokio::test]
    async fn text_that_only_starts_like_a_secret_comes_out_intact() {
        let build = Build::new();
        let executing = build.execute();
        build.send(&["see s3cr3t-value-01"]).await.unwrap();
        build.send(&["99 and s3c"]).await.unwrap();
        build.send(&["", "onds."]).await.unwrap();
        executing.complete().await;
        assert_eq!(
            build.stored().await,
            ["see ", "s3cr3t-value-0199 and ", "\ns3conds."]
        );
    }

    #[tokio::test]
    async fn builds_do_not_share_pending_output() {
        let one = Build::new();
        let other = Build {
            outputs: one.outputs.clone(),
            id: Uuid::new_v4(),
            ..Build::new()
        };
        let (first, second) = (one.execute(), other.execute());
        one.send(&[&SECRET[..10]]).await.unwrap();
        // Completes the first build's secret, but is another build's output.
        other.send(&[&SECRET[10..]]).await.unwrap();
        other.send(&[&SECRET[..10]]).await.unwrap();
        one.send(&[&SECRET[10..]]).await.unwrap();
        other.send(&["!"]).await.unwrap();
        first.complete().await;
        second.complete().await;
        assert_eq!(one.stored().await, ["***"]);
        assert_eq!(
            other.stored().await,
            [&SECRET[10..], &format!("{}!", &SECRET[..10])]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_requests_of_one_build_do_not_interleave() {
        let build = Arc::new(Build::new());
        let executing = build.execute();
        let requests: Vec<_> = (0..MAX_LOG_REQUESTS)
            .map(|n| {
                let build = build.clone();
                tokio::spawn(async move {
                    let (a, b) = (format!("<{n}"), format!("{n}>"));
                    build.send(&[&a, SECRET, &b]).await.unwrap();
                })
            })
            .collect();
        for request in requests {
            request.await.unwrap();
        }
        executing.complete().await;
        let mut stored = build.stored().await;
        stored.sort();
        let expected: Vec<String> = (0..MAX_LOG_REQUESTS)
            .map(|n| format!("<{n}\n***\n{n}>"))
            .collect();
        assert_eq!(stored, expected);
    }

    #[tokio::test]
    async fn requests_waiting_for_one_build_are_limited() {
        let build = Arc::new(Build::new());
        let _executing = build.execute();
        let output = build.outputs.get(build.id).unwrap();
        let writing = output.stream.clone().lock_owned().await;
        let waiting: Vec<_> = (0..MAX_LOG_REQUESTS)
            .map(|_| {
                let build = build.clone();
                tokio::spawn(async move { build.send(&["line"]).await })
            })
            .collect();
        while output.requests.load(Ordering::Acquire) < MAX_LOG_REQUESTS {
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            build.send(&["one too many"]).await,
            Err(OutputError::TooManyRequests)
        ));
        drop(writing);
        for request in waiting {
            request.await.unwrap().unwrap();
        }
        // Refusing one gave its place back.
        build.send(&["after"]).await.unwrap();
        assert_eq!(build.stored().await.len(), MAX_LOG_REQUESTS + 1);
    }

    /// The end of the output is stored once, however the build ends: the runner
    /// finished, it failed or ran out of time, or the execution was dropped
    /// because its deployment was cancelled.
    #[tokio::test]
    async fn every_ending_stores_what_was_held_back_once() {
        for ending in ["complete", "cut off", "dropped"] {
            let build = Build::new();
            let executing = build.execute();
            build.send(&["last line: s3c"]).await.unwrap();
            assert_eq!(build.stored().await, ["last line: "], "{ending}");
            match ending {
                "complete" => executing.complete().await,
                "cut off" => executing.cut_off().await,
                _ => drop(executing),
            }
            assert_eq!(
                build.stored_after_drop(2).await,
                ["last line: ", "s3c"],
                "{ending}"
            );
            assert!(build.outputs.builds().executing.is_empty(), "{ending}");
        }
    }

    #[tokio::test]
    async fn an_ending_waits_for_the_request_being_written() {
        let build = Arc::new(Build::new());
        let executing = build.execute();
        let output = build.outputs.get(build.id).unwrap();
        let writing = output.stream.clone().lock_owned().await;
        let sender = build.clone();
        let request = tokio::spawn(async move { sender.send(&["last s3c"]).await });
        while output.requests.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
        drop(executing);
        drop(writing);
        request.await.unwrap().unwrap();
        assert_eq!(build.stored_after_drop(2).await, ["last ", "s3c"]);
    }

    /// A build that was stopped may have sent most of a value and not the rest.
    #[tokio::test]
    async fn output_that_was_cut_off_inside_a_secret_does_not_show_it() {
        let build = Build::new();
        let executing = build.execute();
        build
            .send(&[&format!("value {}", &SECRET[..20])])
            .await
            .unwrap();
        executing.cut_off().await;
        assert_eq!(build.stored().await, ["value ", "***"]);
    }

    /// The runner cuts each piece of output to a fixed length, so the rest of a
    /// value at the end of such a piece never comes.
    #[tokio::test]
    async fn a_secret_cut_by_the_line_limit_does_not_show_its_start() {
        let build = Build::new();
        let executing = build.execute();
        let filler = "x".repeat(MAX_RUNNER_LOG_LINE_CHARS - 20);
        build
            .send(&[&format!("{filler}{}", &SECRET[..20]), "next"])
            .await
            .unwrap();
        executing.complete().await;
        assert_eq!(build.stored().await, [format!("{filler}***\nnext")]);
    }

    /// A piece of exactly the limit may also be complete, and then the rest of
    /// the value is in the next piece. Nothing in the request tells the two
    /// apart.
    #[tokio::test]
    async fn a_secret_split_after_a_complete_piece_of_the_limit_is_masked() {
        for split in 1..SECRET.len() {
            for one_request in [true, false] {
                let build = Build::new();
                let executing = build.execute();
                let filler = "x".repeat(MAX_RUNNER_LOG_LINE_CHARS - split);
                let first = format!("{filler}{}", &SECRET[..split]);
                let second = format!("{} end", &SECRET[split..]);
                if one_request {
                    build.send(&[&first, &second]).await.unwrap();
                } else {
                    build.send(&[&first]).await.unwrap();
                    build.send(&[&second]).await.unwrap();
                }
                executing.complete().await;
                let stored = build.stored().await.concat();
                assert_eq!(
                    stored.trim_start_matches('x').replace('\n', ""),
                    "*** end",
                    "split at {split}, one request: {one_request}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_request_whose_write_failed_can_be_sent_again() {
        let build = Build::new();
        let executing = build.execute();
        build
            .send(&[&format!("value {}", &SECRET[..10])])
            .await
            .unwrap();
        // A log whose path is a directory cannot be written.
        let broken = Build::new();
        let rest = vec![format!("{} end", &SECRET[10..])];
        let path = broken._dir.path().join("logs");
        std::fs::write(&path, "not a directory").unwrap();
        let failed = build
            .outputs
            .append(build.id, &broken.log, "build", rest.clone())
            .await;
        assert!(matches!(failed, Err(OutputError::Write(_))), "{failed:?}");
        build
            .outputs
            .append(build.id, &build.log, "build", rest)
            .await
            .unwrap();
        executing.complete().await;
        assert_eq!(build.stored().await, ["value ", "*** end"]);
    }

    #[tokio::test]
    async fn a_request_sent_twice_is_masked_both_times() {
        let build = Build::new();
        let executing = build.execute();
        let line = format!("value {SECRET} s3c");
        build.send(&[&line]).await.unwrap();
        build.send(&[&line]).await.unwrap();
        executing.complete().await;
        assert_eq!(build.stored().await, ["value *** ", "s3cvalue *** ", "s3c"]);
    }

    #[tokio::test]
    async fn output_is_withheld_and_said_so_once_when_nothing_can_mask_it() {
        // Never registered here (a restart), and ended.
        let restarted = Build::new();
        let ended = Build::new();
        ended.execute().complete().await;
        for build in [restarted, ended] {
            for _ in 0..3 {
                build.send(&[&format!("late {SECRET}")]).await.unwrap();
            }
            let stored = build.stored().await;
            assert_eq!(stored.len(), 1, "{stored:?}");
            assert!(stored[0].contains("withheld"), "{stored:?}");
            assert!(!stored[0].contains("late"), "{stored:?}");
            let failure = build.outputs.runner_failure(build.id, SECRET);
            assert_eq!(failure, WITHHELD_FAILURE);
        }
    }

    #[tokio::test]
    async fn the_builds_told_about_withheld_output_are_bounded() {
        let build = Build::new();
        for _ in 0..MAX_WITHHELD_BUILDS + 5 {
            build
                .outputs
                .append(Uuid::new_v4(), &build.log, "build", vec!["late".into()])
                .await
                .unwrap();
        }
        assert_eq!(build.outputs.builds().withheld.len(), MAX_WITHHELD_BUILDS);
    }

    #[tokio::test]
    async fn a_runner_failure_message_is_masked() {
        let build = Build::new();
        let _executing = build.execute();
        let failure = |message: &str| build.outputs.runner_failure(build.id, message);
        assert_eq!(
            failure(&format!("step failed\n  KEY={SECRET}")),
            "step failed  KEY=***"
        );
        // Split by a control character that is removed before storing.
        assert_eq!(
            failure(&format!("KEY={}\u{1b}{}", &SECRET[..9], &SECRET[9..])),
            "KEY=***"
        );
        // Cut by the runner in the middle of the value.
        let filler = "x".repeat(MAX_RUNNER_FAILURE_CHARS - 20);
        assert_eq!(
            failure(&format!("{filler}{}", &SECRET[..20])),
            format!("{filler}***")
        );
        // A short message that ends like a value's start was not cut.
        assert_eq!(failure("expected s3cr3t-value"), "expected s3cr3t-value");
    }
}
