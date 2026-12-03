// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::os::unix::fs::symlink;

const DIRECTORY: &str = "/tmp/temps-deployments/deployment-12-1700000000";

/// A stand-in for `/proc` on a host whose `/tmp` is a tmpfs.
struct Proc(tempfile::TempDir);

const HOST_MOUNTS: &str = "\
25 1 8:1 / / rw - ext4 /dev/sda1 rw
30 25 0:33 / /tmp rw - tmpfs tmpfs rw
";

impl Proc {
    fn new(own_mounts: &str) -> Self {
        let proc = Self(tempfile::tempdir().unwrap());
        proc.process("self", own_mounts);
        proc.process("1", own_mounts);
        proc
    }

    fn process(&self, name: &str, mounts: &str) -> PathBuf {
        let path = self.0.path().join(name);
        std::fs::create_dir_all(path.join("fd")).unwrap();
        std::fs::create_dir_all(path.join("ns")).unwrap();
        std::fs::write(path.join("ns/mnt"), "").unwrap();
        std::fs::write(path.join("mountinfo"), mounts).unwrap();
        path
    }

    fn scan(&self) -> HostUse {
        HostUse::scan(self.0.path(), &[PathBuf::from(DIRECTORY)])
    }

    fn used_by(&self) -> Option<String> {
        self.scan()
            .used_by(Path::new(DIRECTORY))
            .map(str::to_string)
    }

    fn unknown(&self) -> Option<String> {
        self.scan()
            .unknown_for(Path::new(DIRECTORY))
            .map(str::to_string)
    }
}

#[test]
fn an_unused_directory_is_neither_used_nor_unknown() {
    let proc = Proc::new(HOST_MOUNTS);
    let other = proc.process("7", HOST_MOUNTS);
    symlink("/", other.join("cwd")).unwrap();
    symlink(format!("{DIRECTORY}0/file"), other.join("fd/3")).unwrap();
    assert_eq!(proc.used_by(), None);
    assert_eq!(proc.unknown(), None);
}

#[test]
fn open_files_and_working_directories_count() {
    for link in ["cwd", "root", "fd/9"] {
        let proc = Proc::new(HOST_MOUNTS);
        let process = proc.process("41", HOST_MOUNTS);
        symlink(format!("{DIRECTORY}/repository/data"), process.join(link)).unwrap();
        let used = proc.used_by().expect(link);
        assert!(used.contains("41"), "{used}");
    }
}

/// A container of another engine or user, which no Docker daemon this process
/// can ask knows. Its namespace names the mount by its filesystem.
#[test]
fn a_bind_mount_in_another_namespace_counts() {
    let proc = Proc::new(HOST_MOUNTS);
    proc.process(
        "88",
        "90 80 0:33 /temps-deployments/deployment-12-1700000000/repository/data /var/lib/db rw - tmpfs tmpfs rw\n",
    );
    assert!(proc.used_by().unwrap().contains("/var/lib/db"));

    // The same path of another filesystem, a sibling, or all of `/tmp`.
    for mounts in [
        "90 80 8:9 /temps-deployments/deployment-12-1700000000/repository /x rw - ext4 x rw\n",
        "90 80 0:33 /temps-deployments/deployment-12-17000000001 /x rw - tmpfs tmpfs rw\n",
        "90 80 0:33 / /x rw - tmpfs tmpfs rw\n",
    ] {
        let proc = Proc::new(HOST_MOUNTS);
        proc.process("88", mounts);
        assert_eq!(proc.used_by(), None, "{mounts}");
    }
}

/// Even from the same filesystem, which its device number does not tell.
#[test]
fn a_mount_below_the_directory_counts() {
    let proc = Proc::new(&format!(
        "{HOST_MOUNTS}44 30 8:1 /srv/data {DIRECTORY}/repository/my\\040data rw - ext4 /dev/sda1 rw\n"
    ));
    let used = proc.used_by().unwrap();
    assert!(used.contains("my data"), "{used}");
}

/// Temps in a container with `/tmp` of the host, or with systemd's
/// PrivateTmp: Docker knows the directory under another path.
#[test]
fn below_a_bind_mount_nothing_is_known() {
    for root in ["/tmp", "/systemd-private-x/tmp"] {
        let proc = Proc::new(&format!(
            "25 1 0:50 / / rw - overlay overlay rw\n30 25 8:1 {root} /tmp rw - ext4 /dev/sda1 rw\n"
        ));
        let why = proc.unknown().unwrap();
        assert!(why.contains("bind mount"), "{why}");
    }
    // Not so for a root filesystem that is a subvolume.
    let proc = Proc::new("25 1 0:30 /@ / rw - btrfs /dev/sda1 rw\n");
    assert_eq!(proc.unknown(), None);
    proc.process(
        "88",
        "90 80 0:30 /@/tmp/temps-deployments/deployment-12-1700000000 /x rw - btrfs x rw\n",
    );
    assert!(proc.used_by().is_some());
}

#[test]
fn without_proc_nothing_is_known_on_linux() {
    let empty = tempfile::tempdir().unwrap();
    let found = HostUse::scan(empty.path(), &[PathBuf::from(DIRECTORY)]);
    assert_eq!(
        found.unknown_for(Path::new(DIRECTORY)).is_some(),
        cfg!(target_os = "linux")
    );
}

/// The sweep's own lock is not a use; any other file of this process is, and
/// so is the lock in any other process.
#[test]
fn only_the_lock_this_process_holds_does_not_count() {
    for (pid, file, counts) in [
        ("41", LOCK_FILE_NAME, false),
        ("41", "repository/file", true),
        ("41", "repository/.temps-scratch.lock", true),
        ("42", LOCK_FILE_NAME, true),
    ] {
        let proc = Proc(tempfile::tempdir().unwrap());
        proc.process("41", HOST_MOUNTS);
        symlink("41", proc.0.path().join("self")).unwrap();
        let process = proc.process(pid, HOST_MOUNTS);
        symlink(format!("{DIRECTORY}/{file}"), process.join("fd/3")).unwrap();
        assert_eq!(proc.used_by().is_some(), counts, "{pid} {file}");
    }
    // Being in the directory counts for this process too.
    let proc = Proc(tempfile::tempdir().unwrap());
    let process = proc.process("41", HOST_MOUNTS);
    symlink("41", proc.0.path().join("self")).unwrap();
    symlink(format!("{DIRECTORY}/{LOCK_FILE_NAME}"), process.join("cwd")).unwrap();
    assert!(proc.used_by().is_some());
}

/// The real thing: this process holds a file open.
#[cfg(target_os = "linux")]
#[test]
fn the_real_proc_shows_an_open_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    let scan = || HostUse::scan(Path::new("/proc"), std::slice::from_ref(&path));
    assert_eq!(scan().used_by(&path), None);
    // Kernel threads and root's own processes.
    let is_root = std::fs::metadata("/proc/self").unwrap().uid() == 0;
    if !is_root {
        assert!(scan().unknown_for(&path).is_some());
    }
    let _open = std::fs::File::create(path.join("file")).unwrap();
    assert!(scan().used_by(&path).is_some());
}

/// Nothing can be said about any directory while a process cannot be read.
#[test]
fn a_process_that_cannot_be_read_makes_every_directory_unknown() {
    for unreadable in ["fd", "mountinfo", "cwd"] {
        let proc = Proc::new(HOST_MOUNTS);
        let process = proc.process("41", HOST_MOUNTS);
        assert_eq!(proc.unknown(), None);
        let path = process.join(unreadable);
        match unreadable {
            // Not a directory, not a file, not a link: errors other than
            // "gone", whoever runs the test.
            "fd" => {
                std::fs::remove_dir(&path).unwrap();
                std::fs::write(&path, "").unwrap();
            }
            "mountinfo" => {
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
            }
            // A link that is none reads as EINVAL, like a zombie's.
            _ => {
                std::fs::write(&path, "").unwrap();
                assert_eq!(proc.unknown(), None);
                continue;
            }
        }
        let why = proc.unknown().expect(unreadable);
        assert!(why.contains("process 41"), "{why}");
    }
}

#[test]
fn processes_hidden_from_this_user_make_every_directory_unknown() {
    let proc = Proc::new(HOST_MOUNTS);
    std::fs::remove_dir_all(proc.0.path().join("1")).unwrap();
    assert!(proc.unknown().unwrap().contains("does not show"));
}

/// A namespace is known once the mounts of one of its processes were read.
#[test]
fn an_unreadable_process_does_not_hide_the_mounts_of_its_namespace() {
    let proc = Proc::new(HOST_MOUNTS);
    let mounts = "90 80 0:33 /temps-deployments/deployment-12-1700000000 /x rw - tmpfs x rw\n";
    for pid in ["41", "42"] {
        let namespace = proc.process(pid, mounts).join("ns/mnt");
        if pid == "42" {
            std::fs::remove_file(&namespace).unwrap();
            std::fs::hard_link(proc.0.path().join("41/ns/mnt"), &namespace).unwrap();
        }
    }
    let first = std::fs::read_dir(proc.0.path())
        .unwrap()
        .flatten()
        .find(|entry| ["41", "42"].iter().any(|pid| entry.file_name() == *pid))
        .unwrap();
    std::fs::remove_file(first.path().join("mountinfo")).unwrap();
    assert!(proc.used_by().is_some());
}
