// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sending a build to Docker and following its answer to the end, also when
//! the connection breaks before the answer is complete.
//!
//! Docker reports a build only through the stream that carries its output. When
//! that stream breaks, the build may have finished or not, and the image name
//! does not tell: an earlier build can have left another image under it. Two
//! things settle it. BuildKit reports the ID of the image it exported and
//! tagged, once, as its last message: when that ID arrived and is the image the
//! name points at, this build produced it. Otherwise the build runs once more,
//! which costs little when it had finished, because its layers are cached.
//! A build in which BuildKit already reported a failed step is not run again:
//! its result is known, whatever became of the connection.
//!
//! The legacy builder reports an ID at the end of every stage, before the image
//! is tagged, so there an ID proves nothing and the build always runs again.
//!
//! A build whose Dockerfile mounts a secret does not come through here: its
//! gRPC solve answers with one result, not with a stream (see
//! [`super::secret_mounts`]).

use super::build_dns::BuildDnsWatch;
use super::build_failure::build_stream_error_text;
use super::build_history::SecretHistoryCleanup;
use super::build_output::{BuildOutput, StreamKey};
use super::podman_build::PodmanBuild;
use super::secret_mounts::emit_buildkit_status;
use super::DockerRuntime;
use crate::build_timings::BuildStepTimer;
use crate::{BuildOutputSecrets, BuildRequest, BuilderError, ImageImportStream, LogCallback};
use bollard::grpc::build::moby::buildkit::v1::StatusResponse;
use bollard::models::{BuildInfo, BuildInfoAux};
use bollard::query_parameters::{BuildImageOptions, BuilderVersion};
use bollard::Docker;
use futures::{Stream, StreamExt};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::{Duration, Instant};
use temps_core::retry::RetryConfig;
use tracing::{error, info, warn};

/// Runs of one build, the first included.
const BUILD_MAX_ATTEMPTS: u32 = 2;
/// Between a broken connection and the next run, so a daemon that is
/// restarting its listener has a moment to come back.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// How Docker's answer to one build request ended.
#[derive(Debug, PartialEq, Eq)]
enum BuildEnd {
    /// The answer is complete and reports no error.
    Finished,
    /// Docker reported that the build, or a step of it, failed.
    Failed(String),
    /// Docker refused the request, or could not be reached to send it.
    Refused(String),
    /// The connection broke while the answer was being read, so the build's
    /// result is unknown.
    Broke {
        error: String,
        /// The image BuildKit had reported exporting and tagging by then.
        image_id: Option<String>,
    },
}

/// Whether `error` means the connection broke while Docker was reporting a
/// build it had accepted. A failure Docker reports, a refused request, an
/// unreachable daemon and a timeout are answers, not broken connections.
///
/// bollard reports every error of reading an accepted build's output as an
/// `IOError`. A `HyperResponseError` is not one of them: it is the text of a
/// refusal that could not be read to its end, and the request stays refused.
fn is_broken_connection(error: &bollard::errors::Error) -> bool {
    matches!(error, bollard::errors::Error::IOError { .. })
}

/// The error of a step that failed the build, among the steps of a BuildKit
/// progress update.
///
/// Two kinds of step carry an error without having failed anything: one that
/// was stopped, because another step failed or the daemon is shutting down, and
/// the import of a build cache, without which BuildKit builds on.
fn failed_step_error(status: &StatusResponse) -> Option<String> {
    status
        .vertexes
        .iter()
        .find(|step| {
            !step.error.is_empty()
                && !step.error.ends_with("context canceled")
                && !step.name.starts_with("importing cache manifest from ")
        })
        .map(|step| step.error.clone())
}

/// Stream the build context in `file` from its start, in bounded chunks. Each
/// chunk is read at its position, so the streams of two runs of a build share
/// the file and not a cursor.
pub(super) fn context_body(file: Arc<std::fs::File>) -> ImageImportStream {
    const CHUNK_BYTES: usize = 64 * 1024;
    Box::pin(futures::stream::try_unfold(
        (file, 0_u64),
        |(file, position)| async move {
            let read = tokio::task::spawn_blocking(move || {
                let mut chunk = vec![0_u8; CHUNK_BYTES];
                let length = file.read_at(&mut chunk, position)?;
                chunk.truncate(length);
                Ok::<_, std::io::Error>((file, chunk))
            });
            let (file, chunk) = read.await.map_err(std::io::Error::other)??;
            if chunk.is_empty() {
                return Ok(None);
            }
            let next = position + chunk.len() as u64;
            Ok(Some((bytes::Bytes::from(chunk), (file, next))))
        },
    ))
}

/// Write a build's output to `output` until its stream ends.
async fn follow_build<S>(
    mut stream: S,
    use_buildkit: bool,
    output: &mut BuildOutput,
    step_timer: &mut BuildStepTimer,
    dns_watch: &mut BuildDnsWatch,
) -> BuildEnd
where
    S: Stream<Item = Result<BuildInfo, bollard::errors::Error>> + Unpin,
{
    let legacy_stream: StreamKey = (String::new(), 0);
    let mut image_id = None;
    let mut failed_step = None;
    while let Some(message) = stream.next().await {
        let info = match message {
            Ok(info) => info,
            Err(error) => {
                let text = build_stream_error_text(&error);
                if !is_broken_connection(&error) {
                    return BuildEnd::Refused(text);
                }
                // The build's result is known once a step failed. BuildKit
                // reports an image only for a build in which none did.
                return match (failed_step, &image_id) {
                    (Some(step_error), None) => BuildEnd::Failed(step_error),
                    _ => BuildEnd::Broke {
                        error: text,
                        image_id,
                    },
                };
            }
        };
        if let Some(text) = info.stream {
            dns_watch.observe_stream(&text);
            output.chunk(legacy_stream.clone(), &text).await;
        }
        if let Some(BuildInfoAux::BuildKit(ref status)) = info.aux {
            step_timer.observe_vertices(&status.vertexes);
            if failed_step.is_none() {
                failed_step = failed_step_error(status);
            }
        }
        if let Some(detail) = info.error_detail {
            return BuildEnd::Failed(
                detail
                    .message
                    .unwrap_or_else(|| "Unknown build error".to_string()),
            );
        }
        match info.aux {
            Some(BuildInfoAux::BuildKit(status)) => {
                emit_buildkit_status(&status, output, dns_watch).await;
            }
            Some(BuildInfoAux::Default(image)) if use_buildkit => image_id = image.id,
            Some(BuildInfoAux::Default(_)) | None => {}
        }
    }
    BuildEnd::Finished
}

/// Whether the image `image_name` points at now is `image_id`.
async fn names_image(docker: &Docker, image_name: &str, image_id: &str) -> bool {
    match docker.inspect_image(image_name).await {
        Ok(image) => image.id.as_deref() == Some(image_id),
        Err(error) => {
            warn!(
                image = %image_name,
                "Could not inspect the image of a build whose connection broke: {error}"
            );
            false
        }
    }
}

impl DockerRuntime {
    /// Build `request` with `options` and write the build's log to its file and
    /// `log_callback`, running the build once more when the connection to Docker
    /// breaks before the result is known (see the module documentation).
    ///
    /// `podman` is what the build needs on Podman, and `None` on any other
    /// engine. `start_time` is the build's, for its step timings.
    pub(super) async fn run_docker_build(
        &self,
        options: BuildImageOptions,
        podman: Option<PodmanBuild>,
        request: &BuildRequest,
        output_secrets: &BuildOutputSecrets,
        log_callback: Option<LogCallback>,
        start_time: Instant,
    ) -> Result<(), BuilderError> {
        // Kiri builds in BuildKit too, whichever request it takes.
        let use_buildkit = self.use_buildkit && podman.is_none();
        let podman = podman.unwrap_or_default();
        let docker = &podman.client(self.require_docker_for_build()?.as_ref());
        // One snapshot for every run, so the second one finds the first one's
        // layers in the cache, taken before the build's log is opened: the log
        // may be inside the context.
        let context = Arc::new(
            self.write_tar_context_file(
                request.context_path.clone(),
                request.dockerfile_path.clone(),
                podman.files,
            )
            .await?,
        );
        // Every sink of the build's output masks its secret values.
        let output = &mut BuildOutput::open(
            &request.log_path,
            log_callback,
            output_secrets.redactor.clone(),
        )
        .await?;
        let build_start = self.sample_build_start();
        let memory_cap_bytes = i64::from(options.memory.unwrap_or_default());
        // Owed from the first request on, whichever way the build ends.
        let mut history_cleanup = None;
        // Kiri takes a classic request although it builds with BuildKit.
        let buildkit_request = options.version == BuilderVersion::BuilderBuildKit;
        let retry = RetryConfig::new(BUILD_MAX_ATTEMPTS).with_base_delay(RETRY_DELAY);
        let mut attempt = 0;
        loop {
            let mut options = options.clone();
            if buildkit_request {
                // A session ID belongs to one build request.
                options.session = Some(uuid::Uuid::new_v4().to_string());
            }
            if use_buildkit {
                history_cleanup
                    .get_or_insert_with(|| SecretHistoryCleanup::new(request, output_secrets));
            }
            let mut step_timer = BuildStepTimer::redacting(output_secrets.redactor.clone());
            let mut dns_watch = BuildDnsWatch::default();
            // The configured registry's credentials, so a `FROM` image in a
            // private registry can be pulled: the daemon does not read the
            // host's `docker login` for an API build.
            let stream = docker.build_image(
                options,
                request.registry_credentials.docker_credentials(),
                Some(bollard::body_try_stream(context_body(context.clone()))),
            );
            let end = follow_build(
                stream,
                use_buildkit,
                output,
                &mut step_timer,
                &mut dns_watch,
            )
            .await;
            output.finish().await;

            let failure = match end {
                BuildEnd::Finished => None,
                BuildEnd::Failed(error) => Some(("ERROR: ", error)),
                BuildEnd::Refused(error) => Some(("ERROR: Build failed: ", error)),
                BuildEnd::Broke { error, image_id } => {
                    let error = output.redact(&error).into_owned();
                    let built = match image_id {
                        Some(id) => names_image(docker, &request.image_name, &id)
                            .await
                            .then_some(id),
                        None => None,
                    };
                    if let Some(id) = built {
                        warn!(
                            image = %request.image_name,
                            image_id = %id,
                            "The connection to Docker broke after the build finished: {error}"
                        );
                        output
                            .line(&format!(
                                "WARNING: The connection to Docker broke at the end of the build \
                                 ({error}). Docker had already reported this build's image, {id}, \
                                 and it is there, so the build succeeded.\n"
                            ))
                            .await;
                        None
                    } else if attempt + 1 < retry.max_attempts {
                        warn!(
                            image = %request.image_name,
                            "The connection to Docker broke before the build's result was known, \
                             running it again: {error}"
                        );
                        output
                            .line(&format!(
                                "WARNING: The connection to Docker broke before it reported the \
                                 build's result ({error}). Running the build again, once; the \
                                 layers that were finished come from the cache.\n"
                            ))
                            .await;
                        if let Some(cleanup) = &history_cleanup {
                            cleanup.remove_before_next_run(output).await;
                        }
                        tokio::time::sleep(retry.compute_delay(attempt)).await;
                        attempt += 1;
                        continue;
                    } else {
                        Some(("ERROR: Build failed: ", error))
                    }
                }
            };

            let result = match failure {
                None => Ok(()),
                Some((prefix, error)) => {
                    let error = output.redact(&error).into_owned();
                    error!(image = %request.image_name, "Build failed: {error}");
                    // `BuilderError::BuildFailed` adds its own "Build failed:"
                    // prefix, so the error carries the text alone.
                    output.line(&format!("{prefix}{error}\n")).await;
                    let (error, log_notes) = self.classify_build_failure(
                        error,
                        &build_start,
                        memory_cap_bytes,
                        use_buildkit,
                        &dns_watch,
                    );
                    if let Some(notes) = log_notes {
                        output.line(&notes).await;
                    }
                    Err(error)
                }
            };
            if let Some(summary) = step_timer.summary(start_time.elapsed()) {
                let summary = output.redact(&summary).into_owned();
                info!(image = %request.image_name, "Build step timings\n{}", summary.trim_end());
                // One deployment log entry per line, like the build output.
                output.lines(&summary).await;
            }
            if let Some(cleanup) = history_cleanup {
                cleanup.report(output).await;
            }
            output.finish().await;
            return result;
        }
    }
}

#[cfg(test)]
mod tests {
    //! Builds against a daemon whose answer breaks off, before and after it
    //! reported the image.

    use super::*;
    use crate::{BuildRequestWithCallback, BuildResult, ImageBuilder};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// The image an earlier build left under the name.
    const EARLIER: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const BUILT: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
    const REBUILT: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";

    /// How a scripted answer to `POST /build` ends.
    #[derive(Clone, Copy)]
    enum Ending {
        /// The chunked body is completed.
        Complete,
        /// The connection closes in the middle of the body.
        Cut,
        /// No answer follows: the build is still running.
        Hang,
    }

    /// The answer to one `POST /build`.
    #[derive(Clone)]
    struct Answer {
        status: &'static str,
        /// Each arrives in a read of its own.
        chunks: Vec<String>,
        ending: Ending,
        /// The image the name points at once the answer ended.
        tags: Option<&'static str>,
    }

    /// One build step's output.
    fn step() -> String {
        "{\"stream\":\"Step 1/1 : FROM scratch\\n\"}\r\n".to_string()
    }

    /// BuildKit's last message: the image it exported and tagged.
    fn exported(id: &str) -> String {
        format!("{{\"id\":\"moby.image.id\",\"aux\":{{\"ID\":\"{id}\"}}}}\r\n")
    }

    /// BuildKit's report that the step `name` ended with `error`.
    fn step_error(name: &str, error: &str) -> String {
        use base64::Engine;
        // A protobuf field holding bytes.
        fn field(number: u8, value: &[u8]) -> Vec<u8> {
            let mut encoded = vec![number << 3 | 2];
            let mut length = value.len();
            while length > 0x7f {
                encoded.push(length as u8 | 0x80);
                length >>= 7;
            }
            encoded.push(length as u8);
            encoded.extend_from_slice(value);
            encoded
        }
        let vertex = [
            field(1, b"sha256:step"),
            field(3, name.as_bytes()),
            field(7, error.as_bytes()),
        ]
        .concat();
        let status = base64::engine::general_purpose::STANDARD.encode(field(1, &vertex));
        format!("{{\"id\":\"moby.buildkit.trace\",\"aux\":\"{status}\"}}\r\n")
    }

    fn answer(chunks: Vec<String>, ending: Ending, tags: Option<&'static str>) -> Answer {
        Answer {
            status: "200 OK",
            chunks,
            ending,
            tags,
        }
    }

    /// A build that finishes and reports `id`.
    fn finished(id: &'static str) -> Answer {
        answer(vec![step(), exported(id)], Ending::Complete, Some(id))
    }

    /// A build cut off before it exported anything.
    fn cut_before_export() -> Answer {
        answer(vec![step()], Ending::Cut, None)
    }

    struct Daemon {
        docker: Docker,
        state: Arc<Mutex<State>>,
    }

    struct State {
        answers: std::collections::VecDeque<Answer>,
        /// The image the build's name points at.
        tagged: Option<String>,
        /// The path and query of each `POST /build`.
        builds: Vec<String>,
        /// The body of each, as sent.
        contexts: Vec<Vec<u8>>,
        /// What `/version` lists as the engine's components.
        components: Vec<&'static str>,
        /// The version of each.
        version: &'static str,
    }

    /// Start a daemon that answers each build with the next of `answers`.
    async fn daemon(tagged: Option<&str>, answers: Vec<Answer>) -> Daemon {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State {
            answers: answers.into(),
            tagged: tagged.map(str::to_string),
            builds: Vec::new(),
            contexts: Vec::new(),
            components: vec!["Engine"],
            version: "1.0.0",
        }));
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, shared.clone()));
            }
        });
        let docker = Docker::connect_with_http(
            &format!("http://{address}"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        Daemon { docker, state }
    }

    /// Answer one request and close the connection.
    async fn serve(mut socket: TcpStream, state: Arc<Mutex<State>>) {
        let _ = socket.set_nodelay(true);
        let mut request = Vec::new();
        let mut buffer = [0_u8; 8192];
        let mut read_until = async |request: &mut Vec<u8>, end: fn(&[u8]) -> bool| {
            while !end(request) {
                match socket.read(&mut buffer).await {
                    Ok(0) | Err(_) => return false,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            true
        };
        if !read_until(&mut request, |bytes| {
            bytes.windows(4).any(|window| window == b"\r\n\r\n")
        })
        .await
        {
            return;
        }
        let head = String::from_utf8_lossy(&request).into_owned();
        let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
        let is_build = head.starts_with("POST") && path.contains("/build?");
        if is_build && !read_until(&mut request, |bytes| bytes.ends_with(b"0\r\n\r\n")).await {
            return;
        }

        if is_build {
            let answer = {
                let mut state = state.lock().unwrap();
                state.builds.push(path);
                let body = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                state.contexts.push(request[body..].to_vec());
                state.answers.pop_front().expect("an unexpected build")
            };
            let head = format!(
                "HTTP/1.1 {}\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\
                 connection: close\r\n\r\n",
                answer.status
            );
            let _ = socket.write_all(head.as_bytes()).await;
            for chunk in &answer.chunks {
                let _ = socket
                    .write_all(format!("{:x}\r\n{chunk}\r\n", chunk.len()).as_bytes())
                    .await;
                // Long enough for the client to read this chunk on its own.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if let Some(id) = answer.tags {
                state.lock().unwrap().tagged = Some(id.to_string());
            }
            match answer.ending {
                Ending::Complete => {
                    let _ = socket.write_all(b"0\r\n\r\n").await;
                }
                Ending::Cut => {}
                Ending::Hang => std::future::pending().await,
            }
            return;
        }

        let tagged = state.lock().unwrap().tagged.clone();
        let (status, body) = if path.contains("/images/json") {
            let images = tagged
                .iter()
                .map(|id| {
                    serde_json::json!({
                        "Id": id, "ParentId": "", "RepoTags": ["app:1"], "RepoDigests": [],
                        "Created": 0, "Size": 7, "SharedSize": -1, "Labels": {}, "Containers": -1,
                    })
                })
                .collect::<Vec<_>>();
            ("200 OK", serde_json::json!(images))
        } else if path.contains("/images/app:1/json") {
            match tagged {
                Some(id) => ("200 OK", serde_json::json!({ "Id": id })),
                None => (
                    "404 Not Found",
                    serde_json::json!({ "message": "No such image: app:1" }),
                ),
            }
        } else if path.contains("/networks?") || path.ends_with("/networks") {
            let network = serde_json::json!({
                "Name": "temps-test-network", "Id": "network", "Driver": "bridge",
            });
            ("200 OK", serde_json::json!([network]))
        } else if path.ends_with("/version") {
            let (components, version) = {
                let state = state.lock().unwrap();
                (state.components.clone(), state.version)
            };
            let components: Vec<_> = components
                .iter()
                .map(|name| serde_json::json!({ "Name": name, "Version": version }))
                .collect();
            ("200 OK", serde_json::json!({ "Components": components }))
        } else {
            ("200 OK", serde_json::json!({}))
        };
        let body = body.to_string();
        let _ = socket
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await;
    }

    /// What a build returned, how often it was requested, and its log.
    struct Outcome {
        result: Result<BuildResult, BuilderError>,
        builds: Vec<String>,
        contexts: Vec<Vec<u8>>,
        log: String,
    }

    impl Outcome {
        fn image(&self) -> &str {
            match &self.result {
                Ok(built) => &built.image_id,
                Err(error) => panic!("the build failed: {error}\n{}", self.log),
            }
        }

        fn error(&self) -> String {
            match &self.result {
                Ok(built) => panic!("the build succeeded with {}\n{}", built.image_id, self.log),
                Err(error) => error.to_string(),
            }
        }
    }

    fn request(context: &std::path::Path) -> BuildRequest {
        std::fs::write(context.join("Dockerfile"), "FROM scratch\n").unwrap();
        BuildRequest {
            pull_base_images: false,
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: Default::default(),
            cache_from: Vec::new(),
            image_name: "app:1".to_string(),
            context_path: context.to_path_buf(),
            dockerfile_path: None,
            build_args: HashMap::new(),
            build_args_buildkit: HashMap::new(),
            platform: None,
            log_path: context.join("build.log"),
        }
    }

    fn runtime(docker: &Docker, use_buildkit: bool) -> DockerRuntime {
        DockerRuntime::new(
            Arc::new(docker.clone()),
            use_buildkit,
            "temps-test-network".to_string(),
        )
    }

    /// Build with a log callback, the way deployments and worker nodes do.
    async fn build(use_buildkit: bool, tagged: Option<&str>, answers: Vec<Answer>) -> Outcome {
        build_on(daemon(tagged, answers).await, use_buildkit).await
    }

    async fn build_on(daemon: Daemon, use_buildkit: bool) -> Outcome {
        let context = tempfile::tempdir().unwrap();
        let request = request(context.path());
        let log_path = request.log_path.clone();
        let result = runtime(&daemon.docker, use_buildkit)
            .build_image_with_callback(BuildRequestWithCallback {
                request,
                log_callback: None,
                output_secrets: Default::default(),
            })
            .await;
        let state = daemon.state.lock().unwrap();
        Outcome {
            result,
            builds: state.builds.clone(),
            contexts: state.contexts.clone(),
            log: std::fs::read_to_string(log_path).unwrap_or_default(),
        }
    }

    /// The query of the one build an engine with `components` was sent.
    async fn build_query(components: Vec<&'static str>, use_buildkit: bool) -> String {
        let daemon = daemon(
            None,
            vec![Answer {
                status: "200 OK",
                chunks: vec!["{\"stream\":\"done\"}\r\n".to_string()],
                tags: Some(BUILT),
                ending: Ending::Complete,
            }],
        )
        .await;
        daemon.state.lock().unwrap().components = components;
        let outcome = build_on(daemon, use_buildkit).await;
        assert_eq!(outcome.image(), BUILT);
        assert_eq!(outcome.builds.len(), 1, "{:?}", outcome.builds);
        outcome.builds[0].clone()
    }

    #[tokio::test]
    async fn docker_is_sent_a_buildkit_request() {
        let query = build_query(vec!["Engine", "containerd", "runc"], true).await;
        assert!(query.contains("version=2"), "{query}");
        assert!(query.contains("session="), "{query}");
        assert!(
            query.contains("extrahosts=host.docker.internal%3Ahost-gateway"),
            "{query}"
        );
    }

    /// Kiri answers `version=2` with a 400, and runs a classic request in
    /// BuildKit.
    #[tokio::test]
    async fn kiri_is_sent_a_classic_request() {
        let query = build_query(vec!["Engine", "Kiri"], true).await;
        assert!(query.contains("version=1"), "{query}");
        assert!(!query.contains("session="), "{query}");
        assert!(query.contains("networkmode=default"), "{query}");
    }

    /// Kiri reports the finished image although it was sent a classic request,
    /// so a connection that breaks after that does not run the build again.
    #[tokio::test]
    async fn a_kiri_build_cut_after_its_image_is_reported_succeeds() {
        let reported = format!("{{\"aux\":{{\"ID\":\"{BUILT}\"}}}}\r\n");
        let cut = answer(vec![step(), reported], Ending::Cut, Some(BUILT));
        let daemon = daemon(None, vec![cut]).await;
        daemon.state.lock().unwrap().components = vec!["Engine", "Kiri"];
        let outcome = build_on(daemon, true).await;
        assert_eq!(outcome.image(), BUILT);
        assert_eq!(outcome.builds.len(), 1, "{:?}", outcome.builds);
    }

    /// A worker node assumes BuildKit without asking the engine.
    #[tokio::test]
    async fn podman_is_never_sent_a_buildkit_request() {
        let query = build_query(vec!["Podman Engine", "Conmon"], true).await;
        assert!(query.contains("version=1"), "{query}");
        assert!(!query.contains("session="), "{query}");
        assert!(query.contains("networkmode=temps-test-network"), "{query}");
    }

    /// Build `dockerfile` with a secret, as a worker node does, on `version`
    /// of Podman.
    async fn podman_secret_build(version: &'static str) -> Outcome {
        let daemon = daemon(None, vec![finished(BUILT)]).await;
        {
            let mut state = daemon.state.lock().unwrap();
            state.components = vec!["Podman Engine", "Conmon"];
            state.version = version;
        }
        let context = tempfile::tempdir().unwrap();
        let mut request = request(context.path());
        let log_path = request.log_path.clone();
        request.build_secrets =
            crate::BuildSecrets::new([("TOKEN".to_string(), "s3cr3t".to_string())].into());
        let result = runtime(&daemon.docker, true)
            .build_image_with_callback(BuildRequestWithCallback {
                request,
                log_callback: None,
                output_secrets: Default::default(),
            })
            .await;
        let state = daemon.state.lock().unwrap();
        Outcome {
            result,
            builds: state.builds.clone(),
            contexts: state.contexts.clone(),
            log: std::fs::read_to_string(log_path).unwrap_or_default(),
        }
    }

    /// Podman takes the secret out of the context by the name in `secrets`.
    #[tokio::test]
    async fn podman_is_sent_a_secret_as_a_file_that_its_request_names() {
        let outcome = podman_secret_build("6.0.0").await;
        assert_eq!(outcome.image(), BUILT);
        let query = urlencoding::decode(&outcome.builds[0]).unwrap();
        let (_, file) = query
            .split_once(r#"secrets=["id=TOKEN,src="#)
            .expect(&query);
        let file = file.strip_suffix(r#""]"#).expect(&query);
        assert!(file.starts_with(".temps-build-secret-"), "{query}");
        assert!(!query.contains("s3cr3t"), "{query}");
        let context = String::from_utf8_lossy(&outcome.contexts[0]);
        assert!(context.contains(file), "the context has no {file}");
        assert!(context.contains("s3cr3t"), "the file is empty");
    }

    /// An older one would ignore the parameter or the mount, so the secret
    /// never leaves this process.
    #[tokio::test]
    async fn an_older_podman_is_sent_no_secret() {
        let outcome = podman_secret_build("5.8.0").await;
        let error = outcome.error();
        assert!(error.contains("Podman 6.0 or later"), "{error}");
        assert!(outcome.builds.is_empty(), "{:?}", outcome.builds);
    }

    /// Podman answers a plain `extrahosts` value with a 400.
    #[tokio::test]
    async fn podman_is_sent_extra_hosts_as_a_json_array() {
        let query = build_query(vec!["Podman Engine", "Conmon"], false).await;
        assert!(query.contains("version=1"), "{query}");
        assert!(
            query.contains("extrahosts=%5B%22host.docker.internal%3Ahost-gateway%22%5D"),
            "{query}"
        );
    }

    /// The reported failure (issue #2759): every step finished and the image was
    /// reported, but the end of the last message came separately, which the client
    /// reads as "bytes remaining on stream".
    #[tokio::test]
    async fn a_build_whose_stream_breaks_after_the_export_succeeds() {
        let mut chunks = vec![step(), exported(BUILT)];
        let last = chunks.pop().unwrap();
        chunks.push(last.trim_end().to_string());
        chunks.push("\r".to_string());
        let outcome = build(
            true,
            Some(EARLIER),
            vec![answer(chunks, Ending::Complete, Some(BUILT))],
        )
        .await;
        assert_eq!(outcome.image(), BUILT);
        assert_eq!(outcome.builds.len(), 1);
        assert!(
            outcome
                .log
                .contains("WARNING: The connection to Docker broke at the end of the build (bytes remaining on stream)"),
            "{}",
            outcome.log
        );
        assert!(!outcome.log.contains("ERROR"), "{}", outcome.log);
    }

    #[tokio::test]
    async fn a_build_whose_connection_is_cut_after_the_export_succeeds() {
        let cut = answer(vec![step(), exported(BUILT)], Ending::Cut, Some(BUILT));
        let outcome = build(true, None, vec![cut]).await;
        assert_eq!(outcome.image(), BUILT);
        assert_eq!(outcome.builds.len(), 1);
    }

    /// The same for the build without a log callback.
    #[tokio::test]
    async fn a_build_without_a_callback_survives_a_broken_stream() {
        let cut = answer(vec![exported(BUILT)], Ending::Cut, Some(BUILT));
        let daemon = daemon(None, vec![cut_before_export(), cut]).await;
        let context = tempfile::tempdir().unwrap();
        let built = runtime(&daemon.docker, true)
            .build_image(request(context.path()))
            .await
            .expect("the second build finishes");
        assert_eq!(built.image_id, BUILT);
        assert_eq!(daemon.state.lock().unwrap().builds.len(), 2);
    }

    /// An image an earlier build left under the name is not this build's result:
    /// the build runs again and its own image is returned.
    #[tokio::test]
    async fn a_build_cut_before_the_export_runs_again_and_ignores_an_earlier_image() {
        let outcome = build(
            true,
            Some(EARLIER),
            vec![cut_before_export(), finished(REBUILT)],
        )
        .await;
        assert_eq!(outcome.image(), REBUILT);
        assert_eq!(outcome.builds.len(), 2);
        assert!(
            outcome.log.contains("Running the build again, once"),
            "{}",
            outcome.log
        );
        assert!(!outcome.log.contains("ERROR"), "{}", outcome.log);

        // Each request opens a BuildKit session of its own.
        let session = |query: &str| {
            query
                .split(['?', '&'])
                .find(|pair| pair.starts_with("session="))
                .map(str::to_string)
                .expect("a session")
        };
        assert_ne!(session(&outcome.builds[0]), session(&outcome.builds[1]));
    }

    /// The reported image must also be the one the name points at.
    #[tokio::test]
    async fn a_reported_image_the_name_does_not_point_at_is_not_accepted() {
        let untagged = answer(vec![step(), exported(BUILT)], Ending::Cut, None);
        let outcome = build(true, Some(EARLIER), vec![untagged, finished(REBUILT)]).await;
        assert_eq!(outcome.image(), REBUILT);
        assert_eq!(outcome.builds.len(), 2);
    }

    /// The legacy builder reports an ID for every stage, so an ID that matches the
    /// name can be an earlier build's.
    #[tokio::test]
    async fn a_legacy_builder_stage_is_not_taken_for_the_image() {
        let stage = answer(vec![step(), exported(EARLIER)], Ending::Cut, None);
        let outcome = build(false, Some(EARLIER), vec![stage, finished(REBUILT)]).await;
        assert_eq!(outcome.image(), REBUILT);
        assert_eq!(outcome.builds.len(), 2);
    }

    #[tokio::test]
    async fn a_build_that_breaks_twice_fails() {
        let outcome = build(
            true,
            Some(EARLIER),
            vec![cut_before_export(), cut_before_export()],
        )
        .await;
        assert!(
            outcome.error().starts_with("Build failed: "),
            "{}",
            outcome.error()
        );
        assert_eq!(outcome.builds.len(), 2);
        assert!(
            outcome.log.contains("ERROR: Build failed: "),
            "{}",
            outcome.log
        );
    }

    /// Docker's own answers end the build at once: a failed step, and a refused
    /// request. So does a failure in the second run.
    #[tokio::test]
    async fn a_build_docker_reports_as_failed_is_not_run_again() {
        let reason = "process \"/bin/sh -c make\" did not complete successfully: exit code: 2";
        let failure = answer(
            vec![
                step(),
                serde_json::json!({ "errorDetail": { "message": reason }, "error": reason })
                    .to_string()
                    + "\r\n",
            ],
            Ending::Cut,
            None,
        );
        let refused = Answer {
            status: "500 Internal Server Error",
            ..answer(
                vec![serde_json::json!({ "message": reason }).to_string()],
                Ending::Complete,
                None,
            )
        };
        for (answers, expected_builds) in [
            (vec![failure.clone()], 1),
            (vec![refused], 1),
            (vec![cut_before_export(), failure], 2),
        ] {
            let outcome = build(true, Some(EARLIER), answers).await;
            assert!(outcome.error().contains(reason), "{}", outcome.error());
            assert_eq!(outcome.builds.len(), expected_builds);
            assert!(outcome.log.contains(reason), "{}", outcome.log);
        }
    }

    /// A refusal stays a refusal when its text is cut off.
    #[tokio::test]
    async fn a_refused_build_whose_error_is_cut_off_is_not_run_again() {
        let refused = Answer {
            status: "500 Internal Server Error",
            ..answer(vec!["{\"message\":\"no spa".to_string()], Ending::Cut, None)
        };
        let outcome = build(true, Some(EARLIER), vec![refused, finished(REBUILT)]).await;
        assert!(
            outcome.error().starts_with("Build failed: "),
            "{}",
            outcome.error()
        );
        assert_eq!(outcome.builds.len(), 1);
    }

    /// The result is known once a step failed, also when the connection breaks
    /// before BuildKit's closing error.
    #[tokio::test]
    async fn a_build_with_a_failed_step_is_not_run_again() {
        let reason = "process \"/bin/sh -c make\" did not complete successfully: exit code: 2";
        let stopped = "process \"/bin/sh -c sleep 5\" did not complete successfully: \
                       exit code: 137: context canceled: context canceled";
        let failed = answer(
            vec![
                step(),
                step_error("[b 2/2] RUN sleep 5", stopped),
                step_error("[a 2/2] RUN make", reason),
            ],
            Ending::Cut,
            None,
        );
        let outcome = build(true, Some(EARLIER), vec![failed, finished(REBUILT)]).await;
        assert_eq!(outcome.error(), format!("Build failed: {reason}"));
        assert_eq!(outcome.builds.len(), 1);
        assert!(
            outcome.log.contains(&format!("ERROR: {reason}\n")),
            "{}",
            outcome.log
        );
    }

    /// A step that was stopped, as when the daemon restarts, and a build cache
    /// that cannot be read do not fail a build, so they do not decide its result.
    #[tokio::test]
    async fn a_step_error_that_does_not_fail_the_build_is_not_taken_for_its_result() {
        let unusable_cache = step_error(
            "importing cache manifest from registry.example.com/app:cache",
            "failed to configure registry cache importer: connection refused",
        );
        let stopped = step_error("[2/2] RUN make", "context canceled");
        let unknown = answer(vec![unusable_cache.clone(), stopped], Ending::Cut, None);
        let outcome = build(true, Some(EARLIER), vec![unknown, finished(REBUILT)]).await;
        assert_eq!(outcome.image(), REBUILT);
        assert_eq!(outcome.builds.len(), 2);

        let built = answer(
            vec![unusable_cache, exported(BUILT)],
            Ending::Cut,
            Some(BUILT),
        );
        let outcome = build(true, Some(EARLIER), vec![built]).await;
        assert_eq!(outcome.image(), BUILT);
        assert_eq!(outcome.builds.len(), 1);
    }

    /// The build's log is inside its context here. It grows from run to run, and
    /// would change the layers that copy the context.
    #[tokio::test]
    async fn both_runs_send_the_same_context_without_the_log() {
        let outcome = build(true, None, vec![cut_before_export(), finished(BUILT)]).await;
        assert_eq!(outcome.image(), BUILT);
        let [first, second] = outcome.contexts.as_slice() else {
            panic!("{} builds", outcome.contexts.len());
        };
        let holds = |name: &[u8]| first.windows(name.len()).any(|window| window == name);
        assert!(holds(b"Dockerfile"));
        assert!(!holds(b"build.log"));
        assert_eq!(first, second);
    }

    /// A context larger than one chunk arrives whole, and a stream dropped
    /// halfway does not move the one that follows.
    #[tokio::test]
    async fn every_stream_of_a_context_starts_at_its_beginning() {
        let content: Vec<u8> = (0..200_000_u32).map(|n| (n % 251) as u8).collect();
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &content).unwrap();
        let file = Arc::new(file);
        let mut dropped = context_body(file.clone());
        dropped.next().await.unwrap().unwrap();
        drop(dropped);
        let mut stream = context_body(file);
        let mut received = Vec::new();
        while let Some(chunk) = stream.next().await {
            received.extend_from_slice(&chunk.unwrap());
        }
        assert!(received == content);
    }

    /// A cancelled or timed-out build is dropped by its caller, before or after its
    /// connection broke, and starts nothing more.
    #[tokio::test]
    async fn a_dropped_build_is_not_run_again() {
        for (answers, expected_builds) in [
            (vec![answer(vec![step()], Ending::Hang, None)], 1),
            // Dropped while it waits to run again.
            (vec![cut_before_export()], 1),
        ] {
            let daemon = daemon(None, answers).await;
            let context = tempfile::tempdir().unwrap();
            let runtime = runtime(&daemon.docker, true);
            let build = runtime.build_image_with_callback(BuildRequestWithCallback {
                request: request(context.path()),
                log_callback: None,
                output_secrets: Default::default(),
            });
            let dropped = tokio::time::timeout(RETRY_DELAY / 2, build).await;
            assert!(dropped.is_err(), "the build was still running");
            tokio::time::sleep(RETRY_DELAY + Duration::from_millis(200)).await;
            assert_eq!(daemon.state.lock().unwrap().builds.len(), expected_builds);
        }
    }

    #[test]
    fn only_a_broken_connection_leaves_the_result_unknown() {
        use bollard::errors::Error;
        let broken = Error::from(std::io::Error::other("bytes remaining on stream"));
        assert!(is_broken_connection(&broken));
        for answered in [
            Error::DockerStreamError {
                error: "exit code: 1".to_string(),
            },
            Error::DockerResponseServerError {
                status_code: 500,
                message: "refused".to_string(),
            },
            Error::RequestTimeoutError,
        ] {
            assert!(!is_broken_connection(&answered), "{answered}");
        }
    }
}
