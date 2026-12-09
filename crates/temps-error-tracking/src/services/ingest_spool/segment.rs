// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The on-disk layout of the error spool.
//!
//! The spool is a directory of segment files named by a zero-padded sequence
//! number. The writer appends to one `NNN.open` segment; sealing renames it
//! to `NNN.seg`, which is the only kind the digester reads, and deletes once
//! every record in it is written. Each record is framed as
//! `len: u32 LE | crc32: u32 LE | payload`, so a frame torn by a crash
//! mid-write is detected and ignored, never half-decoded.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Suffix of the segment the writer is appending to.
pub(super) const OPEN_SUFFIX: &str = "open";
/// Suffix of a sealed segment, ready for the digester.
pub(super) const SEALED_SUFFIX: &str = "seg";
/// Directory, inside the spool, of records that kept failing.
pub(super) const DEAD_LETTER_DIR: &str = "dead-letter";
/// Suffix of the file holding the digester's progress through a segment.
pub(super) const CURSOR_SUFFIX: &str = "cursor";
/// File holding the highest segment number ever used, so a number is never
/// reused once the spool is empty: an old cursor or dead letter must never
/// be taken for a new segment's.
pub(super) const HIGH_WATER_FILE: &str = "high-water";
/// Bytes of framing in front of each payload.
pub(super) const FRAME_HEADER_BYTES: u64 = 8;
/// Spool records carry SDK payloads and client IPs from every project, so
/// only the server's own account may list the spool or read its files,
/// whatever the umask: the API's project permissions do not guard a file.
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;
/// Largest payload a frame may carry. Larger lengths are a torn or corrupt
/// frame, so a reader never allocates from a garbage length.
pub(super) const MAX_FRAME_BYTES: u32 = 64 * 1024 * 1024;

/// The path of segment `seq` with `suffix`.
pub(super) fn segment_path(dir: &Path, seq: u64, suffix: &str) -> PathBuf {
    dir.join(format!("{seq:016}.{suffix}"))
}

/// The sequence number and suffix of a segment file name, or `None` for any
/// other file.
pub(super) fn parse_segment_name(name: &str) -> Option<(u64, &str)> {
    let (stem, suffix) = name.split_once('.')?;
    if stem.len() != 16 || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if suffix != OPEN_SUFFIX && suffix != SEALED_SUFFIX {
        return None;
    }
    Some((stem.parse().ok()?, suffix))
}

/// Every segment in `dir`, sorted by sequence number.
pub(super) fn list_segments(dir: &Path) -> io::Result<Vec<(u64, String, PathBuf)>> {
    let mut segments = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some((seq, suffix)) = parse_segment_name(name) {
            segments.push((seq, suffix.to_string(), entry.path()));
        }
    }
    segments.sort_by_key(|(seq, _, _)| *seq);
    Ok(segments)
}

/// Append one framed record to `file`.
pub(super) fn write_frame(file: &mut File, payload: &[u8]) -> io::Result<u64> {
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|len| *len <= MAX_FRAME_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "spool record of {} bytes exceeds the {MAX_FRAME_BYTES}-byte frame limit",
                    payload.len()
                ),
            )
        })?;
    let mut header = [0_u8; FRAME_HEADER_BYTES as usize];
    header[..4].copy_from_slice(&len.to_le_bytes());
    header[4..].copy_from_slice(&crc32fast::hash(payload).to_le_bytes());
    file.write_all(&header)?;
    file.write_all(payload)?;
    Ok(FRAME_HEADER_BYTES + u64::from(len))
}

/// The records of one segment file.
pub(super) struct SegmentContents {
    /// Payloads of every intact frame, in order.
    pub frames: Vec<Vec<u8>>,
    /// Bytes after the last intact frame: a write torn by a crash, or
    /// corruption. They were never acknowledged, so they are dropped.
    pub torn_bytes: u64,
}

/// Read every intact frame of the segment at `path`.
///
/// Segments are bounded by the writer's seal size plus one record, so the
/// whole file fits the memory the spool is allowed.
pub(super) fn read_segment(path: &Path) -> io::Result<SegmentContents> {
    let mut bytes = Vec::new();
    File::open(path)?.read_to_end(&mut bytes)?;
    Ok(decode_frames(&bytes))
}

/// Split `bytes` into the payloads of its intact frames.
pub(super) fn decode_frames(bytes: &[u8]) -> SegmentContents {
    let mut frames = Vec::new();
    let mut offset = 0_usize;
    while bytes.len() - offset >= FRAME_HEADER_BYTES as usize {
        let mut len_bytes = [0_u8; 4];
        len_bytes.copy_from_slice(&bytes[offset..offset + 4]);
        let mut crc_bytes = [0_u8; 4];
        crc_bytes.copy_from_slice(&bytes[offset + 4..offset + 8]);
        let len = u32::from_le_bytes(len_bytes);
        if len > MAX_FRAME_BYTES {
            break;
        }
        let start = offset + FRAME_HEADER_BYTES as usize;
        let end = start + len as usize;
        if end > bytes.len() {
            break;
        }
        let payload = &bytes[start..end];
        if crc32fast::hash(payload) != u32::from_le_bytes(crc_bytes) {
            break;
        }
        frames.push(payload.to_vec());
        offset = end;
    }
    SegmentContents {
        frames,
        torn_bytes: (bytes.len() - offset) as u64,
    }
}

/// Options that create a file only the server's account can read. A mode
/// applies when the file is created; [`make_private_dir`] tightens files an
/// older version left.
pub(super) fn private_options() -> OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut, reason = "a mode is set on Unix only"))]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(PRIVATE_FILE_MODE);
    }
    options
}

/// Write `bytes` to `path`, created only the server's account can read.
pub(super) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    private_options()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?
        .write_all(bytes)
}

/// Create `dir` if needed, and make it and the files directly in it private
/// to the server's account, tightening what an older version created with
/// the umask's modes.
pub(super) fn make_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(PRIVATE_DIR_MODE)
            .create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_file() && metadata.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Create (or open for append) the segment `seq` the writer appends to.
pub(super) fn open_for_append(dir: &Path, seq: u64) -> io::Result<File> {
    private_options()
        .create(true)
        .append(true)
        .open(segment_path(dir, seq, OPEN_SUFFIX))
}

/// Seal segment `seq`: rename it so the digester picks it up, then sync the
/// directory so the rename survives a crash.
pub(super) fn seal(dir: &Path, seq: u64) -> io::Result<()> {
    fs::rename(
        segment_path(dir, seq, OPEN_SUFFIX),
        segment_path(dir, seq, SEALED_SUFFIX),
    )?;
    sync_dir(dir)
}

/// Flush a directory's entries (renames, creations) to disk.
pub(super) fn sync_dir(dir: &Path) -> io::Result<()> {
    // Opening a directory read-only and calling fsync is how POSIX makes a
    // rename durable; on platforms that refuse it the rename is still
    // atomic, only its durability waits for the next flush.
    match File::open(dir).and_then(|handle| handle.sync_all()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(error),
    }
}

/// Total size of every file in `dir` (not recursing), for the disk cap.
pub(super) fn segment_bytes(dir: &Path) -> io::Result<u64> {
    let mut total = 0_u64;
    for (_, _, path) in list_segments(dir)? {
        total = total.saturating_add(fs::metadata(&path)?.len());
    }
    Ok(total)
}

/// Record that segment numbers up to `seq` are used. Durable before the
/// segment receives its first acknowledged record.
pub(super) fn write_high_water(dir: &Path, seq: u64) -> io::Result<()> {
    let mut file = private_options()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dir.join(HIGH_WATER_FILE))?;
    file.write_all(seq.to_string().as_bytes())?;
    file.sync_data()
}

/// The highest segment number in use anywhere in the spool: segments,
/// cursors, dead letters and the high-water file. The next segment takes
/// the number after it.
pub(super) fn highest_used_seq(dir: &Path) -> io::Result<u64> {
    let mut highest = std::fs::read_to_string(dir.join(HIGH_WATER_FILE))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let leading_seq = |name: &str| -> Option<u64> {
        let digits = name.get(..16)?;
        digits
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| digits.parse().ok())
            .flatten()
    };
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(seq) = entry.file_name().to_str().and_then(leading_seq) {
            highest = highest.max(seq);
        }
    }
    let letters = dir.join(DEAD_LETTER_DIR);
    if letters.is_dir() {
        for entry in std::fs::read_dir(letters)? {
            let entry = entry?;
            if let Some(seq) = entry.file_name().to_str().and_then(leading_seq) {
                highest = highest.max(seq);
            }
        }
    }
    Ok(highest)
}

/// Remove cursors whose segment is gone: left by a crash between the two
/// deletes of an older version, they would otherwise apply to nothing, or,
/// worse, to a new segment given the same number.
pub(super) fn remove_orphan_cursors(dir: &Path) -> io::Result<usize> {
    let mut removed = 0;
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((stem, suffix)) = name.split_once('.') else {
            continue;
        };
        if suffix != CURSOR_SUFFIX || stem.len() != 16 {
            continue;
        }
        let Ok(seq) = stem.parse::<u64>() else {
            continue;
        };
        let has_segment = [SEALED_SUFFIX, OPEN_SUFFIX]
            .iter()
            .any(|suffix| segment_path(dir, seq, suffix).exists());
        if !has_segment {
            std::fs::remove_file(&path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = open_for_append(dir.path(), 1).unwrap();
        write_frame(&mut file, b"first").unwrap();
        write_frame(&mut file, b"second").unwrap();
        drop(file);
        let contents = read_segment(&segment_path(dir.path(), 1, OPEN_SUFFIX)).unwrap();
        assert_eq!(contents.frames, vec![b"first".to_vec(), b"second".to_vec()]);
        assert_eq!(contents.torn_bytes, 0);
    }

    #[test]
    fn a_torn_tail_is_dropped_and_the_intact_frames_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = open_for_append(dir.path(), 1).unwrap();
        write_frame(&mut file, b"kept").unwrap();
        write_frame(&mut file, b"torn-record").unwrap();
        drop(file);
        let path = segment_path(dir.path(), 1, OPEN_SUFFIX);
        let bytes = fs::read(&path).unwrap();
        // Cut the second frame in half, as a crash mid-write would.
        fs::write(&path, &bytes[..bytes.len() - 4]).unwrap();
        let contents = read_segment(&path).unwrap();
        assert_eq!(contents.frames, vec![b"kept".to_vec()]);
        assert_eq!(contents.torn_bytes, 8 + 11 - 4);
    }

    #[test]
    fn a_corrupt_frame_stops_the_read() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&3_u32.to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes()); // wrong checksum
        bytes.extend_from_slice(b"abc");
        let contents = decode_frames(&bytes);
        assert!(contents.frames.is_empty());
        assert_eq!(contents.torn_bytes, 11);
    }

    #[test]
    fn segment_names_parse_only_spool_files() {
        assert_eq!(
            parse_segment_name("0000000000000042.seg"),
            Some((42, SEALED_SUFFIX))
        );
        assert_eq!(
            parse_segment_name("0000000000000042.open"),
            Some((42, OPEN_SUFFIX))
        );
        assert_eq!(parse_segment_name("42.seg"), None);
        assert_eq!(parse_segment_name("0000000000000042.tmp"), None);
        assert_eq!(parse_segment_name("dead-letter"), None);
    }

    #[test]
    fn sealing_renames_the_open_segment() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = open_for_append(dir.path(), 7).unwrap();
        write_frame(&mut file, b"x").unwrap();
        drop(file);
        seal(dir.path(), 7).unwrap();
        let segments = list_segments(dir.path()).unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].0, 7);
        assert_eq!(segments[0].1, SEALED_SUFFIX);
    }
}
