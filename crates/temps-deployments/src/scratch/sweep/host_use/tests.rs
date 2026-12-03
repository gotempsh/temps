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
        let _ = symlink("/", path.join("root"));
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
        let _ = std::fs::remove_file(process.join(link));
        symlink(format!("{DIRECTORY}/repository/data"), process.join(link)).unwrap();
        let used = proc.used_by().expect(link);
        assert!(used.contains("41"), "{used}");
    }
}

/// With files, directories, mounts or memory that its process does not show.
#[test]
fn what_a_thread_alone_uses_counts() {
    let inside = format!("{DIRECTORY}/repository/data");
    for used in ["fd/9", "cwd", "root", "mountinfo", "maps"] {
        let proc = Proc::new(HOST_MOUNTS);
        proc.process("41", HOST_MOUNTS);
        let thread = proc.process("41/task/42", HOST_MOUNTS);
        assert_eq!((proc.used_by(), proc.unknown()), (None, None));
        let path = thread.join(used);
        match used {
            "mountinfo" => std::fs::write(
                path,
                "90 80 0:33 /temps-deployments/deployment-12-1700000000 /x rw - tmpfs x rw\n",
            )
            .unwrap(),
            "maps" => std::fs::write(
                path,
                format!("7f0000000000-7f0000001000 r--s 00000000 00:21 9 {inside}\n"),
            )
            .unwrap(),
            _ => {
                let _ = std::fs::remove_file(&path);
                symlink(&inside, path).unwrap();
            }
        }
        assert!(proc.used_by().is_some(), "{used}");
    }
    let proc = Proc::new(HOST_MOUNTS);
    let process = proc.process("41", HOST_MOUNTS);
    std::fs::write(process.join("task"), "").unwrap();
    assert!(proc.unknown().unwrap().contains("process 41"));
}

/// The real thing: a thread with files of its own.
#[test]
fn the_real_proc_shows_what_a_thread_alone_has_open() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    let (opened, wait_opened) = std::sync::mpsc::channel();
    let (release, wait_release) = std::sync::mpsc::channel::<()>();
    let file = path.join("file");
    let thread = std::thread::spawn(move || {
        // SAFETY: gives this thread, which ends with the test, its own copy
        // of the table of open files.
        assert_eq!(unsafe { libc::unshare(libc::CLONE_FILES) }, 0);
        let _open = std::fs::File::create(file).unwrap();
        opened.send(()).unwrap();
        let _ = wait_release.recv();
    });
    wait_opened.recv().unwrap();
    let scan = HostUse::scan(Path::new("/proc"), std::slice::from_ref(&path));
    drop(release);
    thread.join().unwrap();
    assert!(scan.used_by(&path).is_some());
}

/// Closed, but still read or written through memory.
#[test]
fn a_mapped_file_counts() {
    let proc = Proc::new(HOST_MOUNTS);
    let process = proc.process("41", HOST_MOUNTS);
    let maps = |file: &str| {
        let text = format!(
            "55d0c0000000-55d0c0001000 r-xp 00000000 08:01 77                 /usr/bin/app\n\
             7f0000000000-7f0000001000 rw-s 00000000 00:21 1234               {file}\n\
             7ffc00000000-7ffc00021000 rw-p 00000000 00:00 0                  [stack]\n"
        );
        std::fs::write(process.join("maps"), text).unwrap();
    };
    maps(&format!("{DIRECTORY}0/blob"));
    assert_eq!(proc.used_by(), None);
    for file in ["blob", "repository/a file", "blob (deleted)"] {
        maps(&format!("{DIRECTORY}/{file}"));
        let used = proc.used_by().expect(file);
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
fn without_proc_nothing_is_known() {
    let empty = tempfile::tempdir().unwrap();
    let found = HostUse::scan(empty.path(), &[PathBuf::from(DIRECTORY)]);
    assert!(found.unknown_for(Path::new(DIRECTORY)).is_some());
}

/// The real thing: this process holds a file open, then maps it.
#[test]
fn the_real_proc_shows_open_and_mapped_files() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    let scan = || HostUse::scan(Path::new("/proc"), std::slice::from_ref(&path));
    assert_eq!(scan().used_by(&path), None);
    let open = std::fs::File::create_new(path.join("file")).unwrap();
    assert!(scan().used_by(&path).is_some());
    drop(open);
    assert_eq!(scan().used_by(&path), None);

    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(path.join("file"))
        .unwrap();
    file.set_len(1).unwrap();
    // SAFETY: a new private mapping of one page, which nothing accesses.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            1,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            std::os::fd::AsRawFd::as_raw_fd(&file),
            0,
        )
    };
    assert_ne!(mapped, libc::MAP_FAILED);
    drop(file);
    assert!(scan().used_by(&path).is_some());
    // SAFETY: the mapping made above, which is not used after this.
    assert_eq!(unsafe { libc::munmap(mapped, 1) }, 0);
    assert_eq!(scan().used_by(&path), None);
}

/// Nothing can be said about any directory while a process cannot be read.
#[test]
fn a_process_that_cannot_be_read_makes_every_directory_unknown() {
    for unreadable in ["fd", "mountinfo", "maps", "cwd"] {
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
            "maps" => std::fs::create_dir(&path).unwrap(),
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

/// Where the kernel does not tell mounts apart.
#[test]
fn a_mount_in_a_directory_is_found_by_its_path() {
    let mounts = tempfile::NamedTempFile::new().unwrap();
    let check = |path: &str| nothing_mounted_below(Path::new(path), mounts.path());
    let line = format!("{HOST_MOUNTS}44 25 8:1 /srv /data/scratch/d/a\\040b rw - ext4 x rw\n");
    std::fs::write(mounts.path(), line).unwrap();
    for path in ["/data/scratch/d", "/data/scratch/d/a b"] {
        let error = check(path).unwrap_err().to_string();
        assert!(error.contains("a b"), "{error}");
    }
    for path in ["/data/scratch/d2", "/data/scratch/d/a"] {
        assert!(check(path).is_ok(), "{path}");
    }
    let missing = nothing_mounted_below(Path::new("/data"), Path::new("/proc/none"));
    assert!(missing.is_err());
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

/// One that was read first may list no mounts at all.
#[test]
fn a_process_with_another_root_does_not_speak_for_its_namespace() {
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
        .unwrap()
        .path();
    let jail = tempfile::tempdir().unwrap();
    std::fs::write(first.join("mountinfo"), "").unwrap();
    std::fs::remove_file(first.join("root")).unwrap();
    symlink(jail.path(), first.join("root")).unwrap();
    assert!(proc.used_by().is_some());
}

/// Nobody there shows what is mounted outside it.
#[test]
fn a_namespace_with_nothing_but_a_chroot_is_unknown() {
    let proc = Proc::new(HOST_MOUNTS);
    let process = proc.process("41", "");
    let jail = tempfile::tempdir().unwrap();
    std::fs::remove_file(process.join("root")).unwrap();
    symlink(jail.path(), process.join("root")).unwrap();
    let why = proc.unknown().unwrap();
    assert!(
        why.contains("process 41") && why.contains("chroot"),
        "{why}"
    );

    // Another process there shows it, whichever of them is read first.
    for pids in [["41", "42"], ["42", "41"]] {
        let proc = Proc::new(HOST_MOUNTS);
        for pid in pids {
            proc.process(pid, HOST_MOUNTS);
        }
        let path = |name: &str| proc.0.path().join(name);
        std::fs::remove_file(path("42/ns/mnt")).unwrap();
        std::fs::hard_link(path("41/ns/mnt"), path("42/ns/mnt")).unwrap();
        std::fs::remove_file(path("41/root")).unwrap();
        symlink(jail.path(), path("41/root")).unwrap();
        assert_eq!(proc.unknown(), None);
        assert_eq!(proc.used_by(), None);
    }
}

/// A container that has all of `/tmp` at another path.
#[test]
fn a_file_open_under_another_path_counts() {
    let proc = Proc::new(HOST_MOUNTS);
    let process = proc.process("41", HOST_MOUNTS);
    let name = Path::new(DIRECTORY).file_name().unwrap();
    let path = Path::new("/host/old").join(name).join("repository/data");
    symlink(path, process.join("fd/3")).unwrap();
    assert!(proc.used_by().is_some());
}

/// Not known under which other path, but plainly used under this one.
#[test]
fn a_file_open_below_a_bind_mount_counts() {
    let proc = Proc::new(
        "25 1 0:50 / / rw - overlay overlay rw\n30 25 8:1 /tmp /tmp rw - ext4 /dev/sda1 rw\n",
    );
    assert_eq!(proc.used_by(), None);
    let process = proc.process("41", "");
    symlink(format!("{DIRECTORY}/file"), process.join("fd/3")).unwrap();
    assert!(proc.used_by().is_some());
    assert!(proc.unknown().is_some());
}
