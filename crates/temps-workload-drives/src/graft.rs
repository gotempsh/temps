// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Hands a drive's current mount to a workload that is already running.
//!
//! A container's bind of a drive is a copy of the mount that existed when
//! the container started. When the node replaces that mount (its mounter
//! died, the source's credential changed), the copy stays dead: Linux
//! carries mounts made *under* a bind into the container, never a
//! replacement *of* the bound mount itself. So the node puts the new mount
//! in place, inside the container's mount namespace. That takes root; a
//! node that is not root leaves the container as it is, and the drive comes
//! back when the workload restarts.

use std::path::Path;

use crate::error::DriveError;

/// What is mounted at exactly `mount_point`, the topmost mount when several
/// are stacked there: its device (`major:minor`), which two mounts of one
/// filesystem share and a remount never does, and whether it is read-only.
pub(crate) fn mounted_at(mountinfo: &str, mount_point: &Path) -> Option<(String, bool)> {
    let wanted = mount_point.to_string_lossy();
    let mut found = None;
    for line in mountinfo.lines() {
        let Some((left, _)) = line.split_once(" - ") else {
            continue;
        };
        let mut fields = left.split(' ');
        let (Some(device), Some(_root), Some(point), Some(options)) =
            (fields.nth(2), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if crate::host::unescape_mountinfo(point) == wanted {
            let read_only = options.split(',').any(|option| option == "ro");
            found = Some((device.to_string(), read_only));
        }
    }
    found
}

/// Whether process `pid` sees at `target` the mount this node now holds at
/// `source`, read-only when it must be. `None` when that cannot be told: the process is gone, its
/// mounts are not readable (this node is not root), or `source` is not
/// mounted.
pub async fn holds_current_mount(
    source: &Path,
    pid: u32,
    target: &Path,
    read_only: bool,
) -> Option<bool> {
    let ours = tokio::fs::read_to_string("/proc/self/mountinfo")
        .await
        .ok()?;
    let theirs = tokio::fs::read_to_string(format!("/proc/{pid}/mountinfo"))
        .await
        .ok()?;
    let (current, _) = mounted_at(&ours, source)?;
    Some(is_current(
        &current,
        mounted_at(&theirs, target).as_ref(),
        read_only,
    ))
}

/// Whether what a workload has mounted is the node's mount, on device
/// `current`. A writable mount where a read-only one was asked for is not:
/// it must be replaced even though it is the same drive.
fn is_current(current: &str, theirs: Option<&(String, bool)>, read_only: bool) -> bool {
    theirs.is_some_and(|(device, is_read_only)| device == current && (*is_read_only || !read_only))
}

/// Replaces what process `pid` has mounted at `target` with the mount this
/// node holds at `source`.
///
/// `target` is walked without following symbolic links: the workload owns
/// its filesystem and could point a parent directory elsewhere.
pub async fn graft(
    source: &Path,
    pid: u32,
    target: &Path,
    read_only: bool,
) -> Result<(), DriveError> {
    let failed = {
        let path = target.display().to_string();
        move |reason: String| DriveError::Reattach {
            pid,
            path: path.clone(),
            reason,
        }
    };
    let (source, target) = (source.to_path_buf(), target.to_path_buf());
    // A thread of its own: it ends inside the workload's mount namespace and
    // must never run anything else.
    let joined = tokio::task::spawn_blocking(move || {
        std::thread::Builder::new()
            .name("drive-graft".to_string())
            .spawn(move || sys::graft(&source, pid, &target, read_only))
            .map_err(|error| format!("starting the thread: {error}"))?
            .join()
            .map_err(|_| "the thread panicked".to_string())?
    })
    .await;
    match joined {
        Ok(result) => result.map_err(failed),
        Err(error) => Err(failed(format!("the task did not finish: {error}"))),
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const OPEN_TREE_CLONE: libc::c_uint = 1;
    const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x4;
    const MOUNT_ATTR_RDONLY: u64 = 0x1;
    const MOUNT_ATTR_NOSUID: u64 = 0x2;
    const MOUNT_ATTR_NODEV: u64 = 0x4;
    const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;

    /// `struct mount_attr` of `mount_setattr(2)`.
    #[repr(C)]
    struct MountAttr {
        attr_set: u64,
        attr_clr: u64,
        propagation: u64,
        userns_fd: u64,
    }

    /// `struct open_how` of `openat2(2)`.
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    fn errno(what: &str) -> String {
        format!("{what}: {}", std::io::Error::last_os_error())
    }

    fn c_path(path: &Path) -> Result<CString, String> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("{} holds a NUL byte", path.display()))
    }

    /// A syscall that returns a new file descriptor.
    fn owned(fd: libc::c_long, what: &str) -> Result<OwnedFd, String> {
        if fd < 0 {
            return Err(errno(what));
        }
        let fd = libc::c_int::try_from(fd).map_err(|_| format!("{what}: not a descriptor"))?;
        // SAFETY: the kernel just returned this descriptor to us and nothing
        // else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub(super) fn graft(
        source: &Path,
        pid: u32,
        target: &Path,
        read_only: bool,
    ) -> Result<(), String> {
        let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
            return Err("the path has no parent directory".to_string());
        };
        if !target.is_absolute() {
            return Err("the path is not absolute".to_string());
        }
        let (source_c, parent_c) = (c_path(source)?, c_path(parent)?);
        let name_c = c_path(Path::new(name))?;

        // The same namespace as ours is no workload's: a process id that was
        // reused, or a container sharing the host's mounts. Nothing there is
        // ours to replace.
        let theirs = std::fs::read_link(format!("/proc/{pid}/ns/mnt"))
            .map_err(|error| format!("reading the mount namespace of process {pid}: {error}"))?;
        let ours = std::fs::read_link("/proc/thread-self/ns/mnt")
            .map_err(|error| format!("reading this process's mount namespace: {error}"))?;
        if theirs == ours {
            return Err(format!("process {pid} shares this node's mount namespace"));
        }
        let namespace = std::fs::File::open(format!("/proc/{pid}/ns/mnt"))
            .map_err(|error| format!("opening the mount namespace of process {pid}: {error}"))?;

        // A private copy of the node's mount, not yet attached anywhere.
        // SAFETY: `source_c` is a valid NUL-terminated string for the call.
        let tree = owned(
            unsafe {
                libc::syscall(
                    libc::SYS_open_tree,
                    libc::AT_FDCWD,
                    source_c.as_ptr(),
                    OPEN_TREE_CLONE | libc::O_CLOEXEC as libc::c_uint,
                )
            },
            "copying the node's mount",
        )?;
        let attr = MountAttr {
            attr_set: MOUNT_ATTR_NOSUID
                | MOUNT_ATTR_NODEV
                | if read_only { MOUNT_ATTR_RDONLY } else { 0 },
            attr_clr: 0,
            // Nothing mounted in the workload may travel back to the node.
            propagation: libc::MS_PRIVATE,
            userns_fd: 0,
        };
        // SAFETY: `attr` is a live `mount_attr` of the size passed, and the
        // empty path with AT_EMPTY_PATH names `tree` itself.
        if unsafe {
            libc::syscall(
                libc::SYS_mount_setattr,
                tree.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                std::ptr::from_ref(&attr),
                std::mem::size_of::<MountAttr>(),
            )
        } != 0
        {
            return Err(errno("setting the copy's options"));
        }

        // SAFETY: plain syscalls on this thread. CLONE_FS is unshared first
        // because a thread sharing its root and working directory with
        // others may not change mount namespace; this thread ends when the
        // function returns and is never reused.
        if unsafe { libc::unshare(libc::CLONE_FS) } != 0 {
            return Err(errno("detaching this thread's working directory"));
        }
        // SAFETY: `namespace` is an open mount-namespace descriptor.
        if unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNS) } != 0 {
            return Err(errno("entering the workload's mount namespace"));
        }

        let how = OpenHow {
            flags: (libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64,
            mode: 0,
            resolve: RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
        };
        // SAFETY: `parent_c` is NUL-terminated and `how` is a live
        // `open_how` of the size passed.
        let directory = owned(
            unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    libc::AT_FDCWD,
                    parent_c.as_ptr(),
                    std::ptr::from_ref(&how),
                    std::mem::size_of::<OpenHow>(),
                )
            },
            "opening the parent directory without following links",
        )?;
        // SAFETY: `directory` is an open directory descriptor.
        if unsafe { libc::fchdir(directory.as_raw_fd()) } != 0 {
            return Err(errno("entering the parent directory"));
        }
        // The dead copy goes first. EINVAL means nothing is mounted there.
        // SAFETY: `name_c` is NUL-terminated; the name is relative to the
        // directory entered above and its last component is not followed.
        if unsafe { libc::umount2(name_c.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) } != 0
            && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL)
        {
            return Err(errno("removing the old mount"));
        }
        // SAFETY: the empty path with MOVE_MOUNT_F_EMPTY_PATH names `tree`;
        // `name_c` is NUL-terminated and relative to the entered directory.
        if unsafe {
            libc::syscall(
                libc::SYS_move_mount,
                tree.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_FDCWD,
                name_c.as_ptr(),
                MOVE_MOUNT_F_EMPTY_PATH,
            )
        } != 0
        {
            return Err(errno("attaching the new mount"));
        }
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    pub(super) fn graft(
        _source: &std::path::Path,
        _pid: u32,
        _target: &std::path::Path,
        _read_only: bool,
    ) -> Result<(), String> {
        Err("mount namespaces exist on Linux only".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "\
36 25 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
412 36 0:71 / /data/drives/mounts/7 rw,nosuid,nodev,relatime shared:220 - fuse.rclone temps-drive-7 rw,user_id=0,group_id=0,allow_other
";

    #[test]
    fn the_device_is_read_from_the_mount_at_exactly_that_point() {
        assert_eq!(
            mounted_at(NODE, Path::new("/data/drives/mounts/7"))
                .map(|m| m.0)
                .as_deref(),
            Some("0:71")
        );
        assert_eq!(
            mounted_at(NODE, Path::new("/")),
            Some(("8:1".to_string(), false))
        );
        assert_eq!(mounted_at(NODE, Path::new("/data/drives/mounts")), None);
        assert_eq!(mounted_at("not a mount table", Path::new("/")), None);
    }

    #[test]
    fn the_topmost_of_stacked_mounts_decides() {
        let stacked = "\
900 800 0:60 / /mnt/drives/shared rw,nosuid,nodev,relatime master:220 - fuse.rclone temps-drive-7 rw
901 900 0:71 / /mnt/drives/shared rw,nosuid,nodev,relatime - fuse.rclone temps-drive-7 rw
";
        assert_eq!(
            mounted_at(stacked, Path::new("/mnt/drives/shared"))
                .map(|m| m.0)
                .as_deref(),
            Some("0:71")
        );
    }

    #[test]
    fn a_mount_point_with_a_space_is_matched_unescaped() {
        let spaced = "77 36 0:50 / /mnt/my\\040drive rw - fuse.rclone temps-drive-1 rw\n";
        assert_eq!(
            mounted_at(spaced, Path::new("/mnt/my drive"))
                .map(|m| m.0)
                .as_deref(),
            Some("0:50")
        );
    }

    #[test]
    fn a_writable_mount_is_not_current_where_a_read_only_one_was_asked_for() {
        // The node mounted the drive after the container started, and the
        // mount travelled into it with the node's own, writable, options.
        let travelled = "\
900 800 8:1 /mounts/7 /data/in ro,relatime master:1 - ext4 /dev/sda1 rw
901 900 0:71 / /data/in rw,nosuid,nodev,relatime master:220 - fuse.rclone temps-drive-7 rw
";
        let seen = mounted_at(travelled, Path::new("/data/in"));
        assert_eq!(seen, Some(("0:71".to_string(), false)));
        assert!(!is_current("0:71", seen.as_ref(), true));
        assert!(is_current("0:71", seen.as_ref(), false));

        let read_only = ("0:71".to_string(), true);
        assert!(is_current("0:71", Some(&read_only), true));
        // Another device is the old mount, whatever its mode.
        assert!(!is_current("0:72", Some(&read_only), true));
        assert!(!is_current("0:71", None, false));
    }

    #[tokio::test]
    async fn a_process_that_is_gone_cannot_be_told() {
        // No process has this id: the kernel's maximum is far below it.
        assert_eq!(
            holds_current_mount(Path::new("/"), u32::MAX, Path::new("/"), false).await,
            None
        );
    }

    #[tokio::test]
    async fn this_node_holds_its_own_mounts() {
        if !cfg!(target_os = "linux") {
            return;
        }
        assert_eq!(
            holds_current_mount(Path::new("/"), std::process::id(), Path::new("/"), false).await,
            Some(true)
        );
    }

    #[tokio::test]
    async fn a_target_without_a_parent_is_refused_before_anything_is_touched() {
        let error = graft(Path::new("/"), std::process::id(), Path::new("/"), false)
            .await
            .unwrap_err();
        assert!(matches!(error, DriveError::Reattach { .. }), "{error}");
        assert!(error.to_string().contains('/'));
    }
}
