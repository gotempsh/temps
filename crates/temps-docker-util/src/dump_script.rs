// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shell script that compresses a command's output into a file without losing
//! the command's exit status.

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Output};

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
