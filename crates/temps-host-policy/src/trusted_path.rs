// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who else could swap the policy file for another one.
//!
//! A file nobody else can write is still theirs if they own it, or if they
//! can write a directory on the way to it: renaming a new file into place
//! needs only that. So every step from `/` to the file, links included, must
//! belong to root or to the user this process runs as, and every directory
//! must keep others from replacing its entries.

use std::path::Path;

use crate::error::HostPolicyError;

/// Refuse `path` when someone other than root and this process's user could
/// change which file it names, or what the file says.
#[cfg(unix)]
pub(crate) fn ensure_trusted(path: &Path) -> Result<(), HostPolicyError> {
    ensure_trusted_for(path, rustix::process::geteuid().as_raw())
}

/// Platforms without Unix owners and modes: the file's access control is the
/// operator's to set there.
#[cfg(not(unix))]
pub(crate) fn ensure_trusted(_path: &Path) -> Result<(), HostPolicyError> {
    Ok(())
}

/// The user, besides root, whose files this process accepts. `None` where
/// owners are not checked.
pub fn trusted_owner() -> Option<u32> {
    #[cfg(unix)]
    return Some(rustix::process::geteuid().as_raw());
    #[cfg(not(unix))]
    return None;
}

/// [`ensure_trusted`] for a process that runs as `user`.
#[cfg(unix)]
fn ensure_trusted_for(path: &Path, user: u32) -> Result<(), HostPolicyError> {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Component, PathBuf};

    /// As many links as Linux follows in one path.
    const MAX_LINKS: usize = 40;
    const STICKY: u32 = 0o1000;

    let unreadable = |source| HostPolicyError::Unreadable {
        path: path.to_path_buf(),
        source,
    };
    // One step of the walk: a name, `..`, or back to `/`.
    let steps = |of: &Path| -> VecDeque<OsString> {
        of.components()
            .filter(|component| !matches!(component, Component::CurDir))
            .map(|component| component.as_os_str().to_os_string())
            .collect()
    };

    let absolute = std::path::absolute(path).map_err(unreadable)?;
    let mut remaining = steps(&absolute);
    let mut at = PathBuf::from("/");
    let mut links = 0;
    while let Some(step) = remaining.pop_front() {
        if step == ".." {
            // `at` was checked on the way down, so its parent was too.
            at.pop();
            continue;
        }
        // Pushing "/" starts again from the root.
        let next = at.join(&step);
        let metadata = std::fs::symlink_metadata(&next).map_err(unreadable)?;
        if metadata.uid() != 0 && metadata.uid() != user {
            return Err(HostPolicyError::UntrustedOwner {
                path: path.to_path_buf(),
                at: next,
                owner: metadata.uid(),
                expected: user,
            });
        }
        if metadata.is_symlink() {
            links += 1;
            if links > MAX_LINKS {
                return Err(HostPolicyError::TooManyLinks {
                    path: path.to_path_buf(),
                });
            }
            let target = std::fs::read_link(&next).map_err(unreadable)?;
            for step in steps(&target).into_iter().rev() {
                remaining.push_front(step);
            }
            continue;
        }
        // In a sticky directory only an entry's owner can replace it, and
        // the entry this path takes is checked for its owner next.
        let mode = metadata.mode() & 0o7777;
        if metadata.is_dir() && mode & 0o022 != 0 && mode & STICKY == 0 {
            return Err(HostPolicyError::ReplaceableByOthers {
                path: path.to_path_buf(),
                directory: next,
                mode,
            });
        }
        at = next;
    }
    Ok(())
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    fn mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// `<temp>/etc/host-policy.toml`, private to this user.
    fn policy() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("etc");
        std::fs::create_dir(&directory).unwrap();
        mode(&directory, 0o755);
        let file = directory.join("host-policy.toml");
        std::fs::write(&file, "").unwrap();
        mode(&file, 0o644);
        (root, directory, file)
    }

    #[test]
    fn a_file_only_its_owner_can_replace_is_trusted() {
        let (_root, _directory, file) = policy();
        ensure_trusted_for(&file, me()).unwrap();
    }

    #[test]
    fn a_file_in_a_directory_others_can_write_is_refused_naming_the_directory() {
        for writable in [0o775, 0o757, 0o777] {
            let (_root, directory, file) = policy();
            mode(&directory, writable);
            let error = ensure_trusted_for(&file, me()).unwrap_err();
            assert!(
                matches!(&error, HostPolicyError::ReplaceableByOthers { directory: at, mode, .. }
                    if at.ends_with("etc") && *mode == writable),
                "{error}"
            );
            assert!(error.to_string().contains("chmod go-w"), "{error}");
        }
    }

    /// Whoever can write a directory further up can swap the whole subtree.
    #[test]
    fn a_directory_further_up_is_checked_too() {
        let (root, _directory, file) = policy();
        mode(root.path(), 0o777);
        assert!(matches!(
            ensure_trusted_for(&file, me()),
            Err(HostPolicyError::ReplaceableByOthers { .. })
        ));
        // As in `/tmp`: others can add entries, not replace this user's.
        mode(root.path(), 0o1777);
        ensure_trusted_for(&file, me()).unwrap();
    }

    /// Seen from a process of another user, this user's file is a stranger's.
    #[test]
    fn a_file_of_a_third_user_is_refused_naming_the_owner() {
        if me() == 0 {
            // Everything here belongs to root, whom every process trusts.
            return;
        }
        let (_root, _directory, file) = policy();
        let error = ensure_trusted_for(&file, me() + 1).unwrap_err();
        assert!(
            matches!(&error, HostPolicyError::UntrustedOwner { owner, expected, .. }
                if *owner == me() && *expected == me() + 1),
            "{error}"
        );
    }

    /// The directory a link points into counts as much as the link's own.
    #[test]
    fn a_link_is_followed_through_directories_that_are_checked() {
        let (_target_root, target_directory, target) = policy();
        let (_root, directory, _file) = policy();
        let link = directory.join("link.toml");
        symlink(&target, &link).unwrap();
        ensure_trusted_for(&link, me()).unwrap();

        mode(&target_directory, 0o777);
        assert!(matches!(
            ensure_trusted_for(&link, me()),
            Err(HostPolicyError::ReplaceableByOthers { .. })
        ));

        // And the link's own directory, with the target's restored.
        mode(&target_directory, 0o755);
        mode(&directory, 0o777);
        assert!(matches!(
            ensure_trusted_for(&link, me()),
            Err(HostPolicyError::ReplaceableByOthers { .. })
        ));
    }

    #[test]
    fn a_relative_link_and_a_link_loop_both_end() {
        let (_root, directory, _file) = policy();
        let link = directory.join("relative.toml");
        symlink("../etc/./host-policy.toml", &link).unwrap();
        ensure_trusted_for(&link, me()).unwrap();

        let (a, b) = (directory.join("a"), directory.join("b"));
        symlink(&a, &b).unwrap();
        symlink(&b, &a).unwrap();
        assert!(matches!(
            ensure_trusted_for(&a, me()),
            Err(HostPolicyError::TooManyLinks { .. })
        ));
    }
}
