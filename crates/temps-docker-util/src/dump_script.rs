// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shell scripts that compress a command's output, into a file or to standard
//! output, without losing the command's exit status.

use crate::helper_limits::{killed_helper_hint, KILLED_EXIT_CODE};

/// A POSIX `sh` script that runs `command` and gzips its standard output into
/// `output_path` (a path that needs no quoting).
///
/// A pipeline's status is its last command's and POSIX `sh` has no `pipefail`,
/// so a dump that fails, or is killed at the container's memory limit, would
/// otherwise look like a complete, shorter one. The status of `command` is
/// carried out of the pipeline in a file, removed first, so a stage killed
/// before it wrote one reads as a failure. The script exits with the status of
/// the stage that failed, after deleting `output_path`.
///
/// `status_path` is where that file goes, inside the container's own
/// filesystem. One script per container may use it.
pub fn gzip_output_script(command: &str, output_path: &str, status_path: &str) -> String {
    let killed = killed_helper_hint(KILLED_EXIT_CODE).unwrap_or_default();
    format!(
        "rm -f {status_path}\n\
         {{ {command}; echo $? > {status_path}; }} | gzip > {output_path}\n\
         gzip_status=$?\n\
         status=$(cat {status_path} 2>/dev/null)\n\
         rm -f {status_path}\n\
         [ \"$status\" = 0 ] && status=$gzip_status\n\
         [ \"$status\" = 0 ] && exit 0\n\
         rm -f {output_path}\n\
         echo \"temps: the dump failed with status ${{status:-unknown}}, gzip with status $gzip_status\" >&2\n\
         [ \"$status\" = {KILLED_EXIT_CODE} ] && echo 'temps: {killed}' >&2\n\
         exit \"${{status:-1}}\""
    )
}

/// What [`gzip_stdout_script`] writes to standard error before the number of
/// bytes it wrote to standard output.
pub const DUMP_SIZE_MARKER: &str = "temps-dump-bytes:";

/// What [`report_cluster_size`] writes to standard error before the size.
pub const DATABASE_SIZE_MARKER: &str = "temps-database-bytes:";

/// A line of `sh` that writes [`DATABASE_SIZE_MARKER`] and the bytes all
/// databases of a PostgreSQL server take on disk to standard error. Put it in
/// front of a [`gzip_stdout_script`] that dumps that server.
///
/// `connection` holds `psql`'s connection options, already quoted. It never
/// fails and gives up after a minute: a size that cannot be read is reported as
/// nothing, and the dump after it reports what is wrong with the server.
pub fn report_cluster_size(connection: &str) -> String {
    format!(
        "PGCONNECT_TIMEOUT=10 PGOPTIONS='-c statement_timeout=60s' \
         psql -X -q -A -t --no-password {connection} -c \"SELECT '{DATABASE_SIZE_MARKER} ' \
         || sum(pg_database_size(oid)) FROM pg_database \
         WHERE datallowconn AND has_database_privilege(oid, 'CONNECT')\" >&2 2>/dev/null || true\n"
    )
}

/// A POSIX `sh` script that runs `command` and writes its gzipped standard
/// output to standard output, so nothing the size of the dump touches a disk.
///
/// The exit status is `command`'s, or gzip's when only that failed, as for
/// [`gzip_output_script`]. Bytes already written cannot be taken back, so the
/// reader must discard them when the script fails. A script that succeeds ends
/// with [`DUMP_SIZE_MARKER`] and the size on standard error: a reader whose
/// connection broke has fewer bytes than that, whatever the exit status.
///
/// Standard output must be a pipe, as it is in a container without a TTY.
pub fn gzip_stdout_script(command: &str) -> String {
    let killed = killed_helper_hint(KILLED_EXIT_CODE).unwrap_or_default();
    format!(
        "d=$(mktemp -d) || exit 1\n\
         exec 4>&1\n\
         size=$({{ {command}; echo $? > \"$d/dump\"; }} | {{ gzip; echo $? > \"$d/gzip\"; }} \
         | tee /dev/fd/4 | wc -c)\n\
         status=$(cat \"$d/dump\" 2>/dev/null)\n\
         gzip_status=$(cat \"$d/gzip\" 2>/dev/null)\n\
         rm -rf \"$d\"\n\
         [ \"$status\" = 0 ] && status=$gzip_status\n\
         [ \"$status\" = 0 ] && {{ echo \"{DUMP_SIZE_MARKER} $((size))\" >&2; exit 0; }}\n\
         echo \"temps: the dump failed with status ${{status:-unknown}}, gzip with status ${{gzip_status:-unknown}}\" >&2\n\
         [ \"$status\" = {KILLED_EXIT_CODE} ] && echo 'temps: {killed}' >&2\n\
         exit \"${{status:-1}}\""
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Output};

    fn run_stdout(command: &str) -> Output {
        Command::new("sh")
            .args(["-c", &gzip_stdout_script(command)])
            .output()
            .expect("run sh")
    }

    #[test]
    fn a_streamed_dump_reports_the_size_it_wrote() {
        // More than a pipe holds, so every stage really streams.
        let result = run_stdout("head -c 3000000 /dev/urandom");

        assert!(result.status.success(), "{result:?}");
        assert_eq!(gunzip(&result.stdout).len(), 3_000_000);
        assert_eq!(
            String::from_utf8_lossy(&result.stderr).trim(),
            format!("{DUMP_SIZE_MARKER} {}", result.stdout.len())
        );
    }

    /// Neither a server that cannot be asked nor a missing `psql` may fail the
    /// dump or end up in it.
    #[test]
    fn a_size_that_cannot_be_read_leaves_the_dump_alone() {
        let script = format!(
            "{}{}",
            report_cluster_size("--host='127.0.0.1' --port=1"),
            gzip_stdout_script("printf 'the dump'")
        );
        let result = Command::new("sh")
            .args(["-c", &script])
            .output()
            .expect("run sh");

        assert!(result.status.success(), "{result:?}");
        assert_eq!(gunzip(&result.stdout), b"the dump");
        assert_eq!(
            String::from_utf8_lossy(&result.stderr).trim(),
            format!("{DUMP_SIZE_MARKER} {}", result.stdout.len())
        );
    }

    #[test]
    fn a_streamed_dump_that_fails_keeps_its_status_and_reports_no_size() {
        for (command, code) in [
            ("{ printf partial; (exit 3); }", 3),
            // The first of two dumps fails: the second must not hide it.
            ("(exit 4) && printf second", 4),
            ("sh -c 'printf partial; kill -9 $$'", 137),
            // The shell that would record the status is gone too.
            ("printf partial; exit 0", 1),
        ] {
            let result = run_stdout(command);
            assert_eq!(result.status.code(), Some(code), "{command}: {result:?}");
            let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
            assert!(!stderr.contains(DUMP_SIZE_MARKER), "{command}: {stderr}");
        }
    }

    /// Run the script for `command` with the real `sh`; the output file's
    /// bytes are `None` when it does not exist.
    fn run(command: &str, output: &str) -> (Output, Option<Vec<u8>>, bool) {
        let dir = tempfile::tempdir().expect("dir");
        let output_path = dir.path().join(output);
        let status_path = dir.path().join("status");
        let script = gzip_output_script(
            command,
            &output_path.display().to_string(),
            &status_path.display().to_string(),
        );
        let result = Command::new("sh")
            .args(["-c", &script])
            .output()
            .expect("run sh");
        (
            result,
            std::fs::read(&output_path).ok(),
            status_path.exists(),
        )
    }

    fn gunzip(compressed: &[u8]) -> Vec<u8> {
        let file = tempfile::NamedTempFile::new().expect("file");
        std::fs::write(file.path(), compressed).expect("write");
        Command::new("gzip")
            .arg("-dc")
            .stdin(std::fs::File::open(file.path()).expect("open"))
            .output()
            .expect("run gzip")
            .stdout
    }

    #[test]
    fn a_complete_dump_is_kept() {
        let (result, dump, leftover) = run("printf 'the dump'", "dump.gz");

        assert!(result.status.success(), "{result:?}");
        assert!(!leftover);
        assert_eq!(gunzip(&dump.expect("dump")), b"the dump");
    }

    #[test]
    fn a_dump_that_fails_half_way_fails_and_is_deleted() {
        let (result, dump, leftover) = run("{ printf partial; (exit 3); }", "dump.gz");

        assert_eq!(result.status.code(), Some(3));
        assert_eq!(dump, None);
        assert!(!leftover);
    }

    #[test]
    fn a_killed_dump_fails_and_names_the_memory_limit() {
        let (result, dump, _) = run("sh -c 'printf partial; kill -9 $$'", "dump.gz");

        assert_eq!(result.status.code(), Some(137));
        assert_eq!(dump, None);
        let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
        assert!(stderr.contains("2048 MiB memory limit"), "{stderr}");
    }

    /// The shell that would record the status is gone too.
    #[test]
    fn a_stage_killed_before_it_recorded_a_status_fails() {
        let (result, dump, _) = run("printf partial; exit 0", "dump.gz");

        assert_eq!(result.status.code(), Some(1));
        assert_eq!(dump, None);
    }

    #[test]
    fn a_gzip_that_cannot_write_fails() {
        let (result, _, _) = run("printf 'the dump'", "missing/dump.gz");

        assert!(!result.status.success());
    }
}
