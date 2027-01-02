// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Lines written to a log after it was archived.
//!
//! A deploy job's log is archived when the job ends, and the container's
//! start-up output is still copied into it for some seconds. Those late lines
//! start a new local file, numbered from 1 again, which holds only the end of
//! the log. This module recognises such a file and puts the two parts back
//! together; [`crate::file_logs::LogService`] does the reading and archiving.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader};

use crate::structured_logs::{LogEntry, LogLevel};

/// Longest first line read to tell when a local log file was started.
const MAX_FIRST_LINE_BYTES: u64 = 1024 * 1024;

/// The empty file left beside a log's path once the log is in the archive.
/// It outlives a restart, so a local file found next to it is known to follow
/// the archived output without asking the archive.
pub(crate) fn archived_marker(log_path: &Path) -> PathBuf {
    let mut path = log_path.as_os_str().to_owned();
    path.push(".archived");
    PathBuf::from(path)
}

/// What comes before the lines of a local log file.
pub(crate) enum EarlierOutput {
    /// Nothing: the local file is the whole log.
    Nothing,
    /// The archived output (or its end), and the number of its last line.
    Archived { text: String, last_line: u64 },
    /// It cannot be told, or it is gone. The notice says so to the reader.
    Missing(&'static str),
}

/// A log line that tells the reader the lines after it may not be the whole
/// log. It is numbered 0, before every real line.
pub(crate) fn missing_notice(reason: &str) -> Result<String, std::io::Error> {
    LogEntry::new(LogLevel::Warning, reason)
        .to_jsonl()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// The first line of `file`, and whether it was read to its end.
pub(crate) async fn first_line(file: &mut File) -> Result<(String, bool), std::io::Error> {
    file.seek(SeekFrom::Start(0)).await?;
    let mut line = Vec::new();
    BufReader::new(file.take(MAX_FIRST_LINE_BYTES))
        .read_until(b'\n', &mut line)
        .await?;
    let complete = (line.len() as u64) < MAX_FIRST_LINE_BYTES || line.ends_with(b"\n");
    Ok((String::from_utf8_lossy(&line).into_owned(), complete))
}

/// Whether `file` holds `line`, reading one line at a time. An entry carries
/// its number and the instant it was written, so a local file holding the
/// archive's last entry holds everything that was archived before it too.
pub(crate) async fn contains_line(file: &mut File, line: &str) -> Result<bool, std::io::Error> {
    file.seek(SeekFrom::Start(0)).await?;
    let mut reader = BufReader::new(file);
    let mut current = Vec::new();
    while reader.read_until(b'\n', &mut current).await? > 0 {
        if current.strip_suffix(b"\n").unwrap_or(&current) == line.as_bytes() {
            return Ok(true);
        }
        current.clear();
    }
    Ok(false)
}

/// How many lines `file` holds, counting an unterminated last one.
pub(crate) async fn count_lines(file: &mut File) -> Result<usize, std::io::Error> {
    file.seek(SeekFrom::Start(0)).await?;
    let mut buffer = vec![0u8; 64 * 1024];
    let (mut lines, mut last) = (0, b'\n');
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            return Ok(lines + usize::from(last != b'\n'));
        }
        lines += buffer[..read].iter().filter(|byte| **byte == b'\n').count();
        last = buffer[read - 1];
    }
}

/// The last line of `text` that is not blank.
pub(crate) fn last_line(text: &str) -> Option<&str> {
    text.lines().rev().find(|line| !line.trim().is_empty())
}

/// The `line` number a structured entry carries, if `line` is one.
pub(crate) fn line_number(line: &str) -> Option<u64> {
    LogEntry::from_jsonl(line).ok().map(|entry| entry.line)
}

/// `line` numbered after the `offset` lines archived before it. Anything that
/// is not a structured entry carries no number and is returned as it is.
pub(crate) fn renumber(line: &str, offset: u64) -> String {
    if offset == 0 {
        return line.to_string();
    }
    let Ok(mut entry) = LogEntry::from_jsonl(line) else {
        return line.to_string();
    };
    entry.line = entry.line.saturating_add(offset);
    serde_json::to_string(&entry).unwrap_or_else(|_| line.to_string())
}

/// The end of `text`, at most `max_bytes` long and starting at a line.
pub(crate) fn last_bytes(text: &str, max_bytes: usize) -> &str {
    let Some(cut) = text.len().checked_sub(max_bytes).filter(|cut| *cut > 0) else {
        return text;
    };
    // The byte before the cut decides whether a line starts right at it.
    match text.as_bytes()[cut - 1..]
        .iter()
        .position(|byte| *byte == b'\n')
    {
        Some(newline) => &text[cut + newline..],
        None => "",
    }
}

/// `earlier` followed by `late`, whose lines are numbered on from `last_line`,
/// cut at the front to `max_bytes`.
pub(crate) fn join(earlier: &str, last_line: u64, late: &str, max_bytes: usize) -> String {
    let mut renumbered = String::with_capacity(late.len());
    for line in late.lines() {
        renumbered.push_str(&renumber(line, last_line));
        renumbered.push('\n');
    }
    let late = last_bytes(&renumbered, max_bytes);
    if late.len() < renumbered.len() {
        // Lines between the two parts were cut, so nothing may go before.
        return late.to_string();
    }
    let separator = if earlier.is_empty() || earlier.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let room = max_bytes.saturating_sub(late.len() + separator.len());
    format!("{}{separator}{late}", last_bytes(earlier, room))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_bytes_starts_at_a_line_and_stays_within_the_bound() {
        assert_eq!(last_bytes("aa\nbb\ncc\n", 100), "aa\nbb\ncc\n");
        assert_eq!(last_bytes("aa\nbb\ncc\n", 9), "aa\nbb\ncc\n");
        assert_eq!(last_bytes("aa\nbb\ncc\n", 6), "bb\ncc\n");
        assert_eq!(last_bytes("aa\nbb\ncc\n", 5), "cc\n");
        assert_eq!(last_bytes("aa\nbb\ncc\n", 2), "");
        assert_eq!(last_bytes("aa\nbb\ncc\n", 0), "");
        // A cut inside a character must not panic.
        assert_eq!(last_bytes("🐳🐳\nok\n", 9), "ok\n");
    }

    #[test]
    fn join_numbers_on_and_keeps_plain_text() {
        let mut entry = LogEntry::new(LogLevel::Info, "late");
        entry.line = 1;
        let late = format!("{}plain\n", entry.to_jsonl().unwrap());
        let joined = join("first", 7, &late, usize::MAX);
        let lines: Vec<&str> = joined.lines().collect();
        assert_eq!(lines[0], "first");
        assert_eq!(line_number(lines[1]), Some(8));
        assert_eq!(lines[2], "plain");
        assert_eq!(join("a\nb\n", 0, "c\n", 4), "b\nc\n");
        // Never a gap: with a late line cut, "a" must not take its room.
        assert_eq!(join("a\n", 0, "bbbb\nc\n", 4), "c\n");
    }

    #[test]
    fn renumber_changes_only_the_number() {
        let entry = LogEntry::new(LogLevel::Error, "🐳 \"quoted\" \\ text")
            .with_metadata(serde_json::json!({ "b": 1.5, "a": [null, true] }));
        let original = serde_json::to_string(&entry).unwrap();
        let expected = original.replace("\"line\":0", "\"line\":41");
        assert_eq!(renumber(&original, 41), expected);
    }
}
