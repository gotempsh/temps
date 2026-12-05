// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::future::Future;
use std::time::Duration;

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

/// `Drop` hands the removal to the blocking pool.
async fn wait_until_gone(path: &Path) -> bool {
    for _ in 0..200 {
        if !path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn directories_are_private_and_under_the_data_directory() {
    let data = tempfile::tempdir().unwrap();
    let root = DeploymentScratchRoot::new(data.path());
    let dir = root.create(7).await.unwrap();

    let expected_root = data.path().canonicalize().unwrap().join(SCRATCH_DIR_NAME);
    assert_eq!(dir.path().parent(), Some(expected_root.as_path()));
    assert!(dir.path().is_absolute());
    assert_eq!(mode(&expected_root), 0o700);
    assert_eq!(mode(dir.path()), 0o700);
    assert_eq!(mode(&dir.path().join(LOCK_FILE_NAME)), 0o600);
    let name = dir.path().file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("deployment-7-"), "{name}");
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_loose_root_is_made_private_again() {
    let data = tempfile::tempdir().unwrap();
    let root = DeploymentScratchRoot::new(data.path());
    std::fs::create_dir(root.path()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o777)).unwrap();

    let _dir = root.create_dir(1, false).await.unwrap();
    assert_eq!(mode(root.path()), 0o700);
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_root_that_is_a_link_or_a_file_is_refused() {
    let data = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let root = DeploymentScratchRoot::new(data.path());
    std::os::unix::fs::symlink(elsewhere.path(), root.path()).unwrap();
    let error = root.create(3).await.unwrap_err();
    assert!(
        matches!(&error, ScratchError::RootNotADirectory { path } if path == &root.path().display().to_string()),
        "{error}"
    );
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);

    std::fs::remove_file(root.path()).unwrap();
    std::fs::write(root.path(), "").unwrap();
    let error = root.create(3).await.unwrap_err();
    assert!(
        matches!(error, ScratchError::RootNotADirectory { .. }),
        "{error}"
    );
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn the_same_deployment_never_shares_a_directory() {
    let data = tempfile::tempdir().unwrap();
    let root = DeploymentScratchRoot::new(data.path());
    let first = root.create_dir(100, false).await.unwrap();
    let second = root.create_dir(100, false).await.unwrap();
    assert_ne!(first.path(), second.path());
    first.remove().await.unwrap();
    assert!(second.path().is_dir());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn remove_deletes_the_tree_once() {
    let data = tempfile::tempdir().unwrap();
    let dir = DeploymentScratchRoot::new(data.path())
        .create_dir(1, false)
        .await
        .unwrap();
    std::fs::create_dir_all(dir.path().join("repository/src")).unwrap();
    std::fs::write(dir.path().join("repository/src/main.rs"), "fn main() {}").unwrap();

    dir.remove().await.unwrap();
    assert!(!dir.path().exists());
    dir.remove().await.unwrap();
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn dropping_removes_the_tree() {
    let data = tempfile::tempdir().unwrap();
    let dir = DeploymentScratchRoot::new(data.path())
        .create_dir(1, false)
        .await
        .unwrap();
    let path = dir.path().to_path_buf();
    std::fs::write(path.join("file"), "x").unwrap();
    drop(dir);
    assert!(wait_until_gone(&path).await);
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn read_only_directories_are_removed() {
    let data = tempfile::tempdir().unwrap();
    let dir = DeploymentScratchRoot::new(data.path())
        .create_dir(1, false)
        .await
        .unwrap();
    let cache = dir.path().join("repository/cache/module");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("go.mod"), "module example").unwrap();
    for directory in [cache.clone(), cache.parent().unwrap().to_path_buf()] {
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o555)).unwrap();
    }

    dir.remove().await.unwrap();
    assert!(!dir.path().exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_failed_removal_keeps_the_lock_file_and_releases_the_lock() {
    let data = tempfile::tempdir().unwrap();
    let dir = DeploymentScratchRoot::new(data.path())
        .create_dir(1, false)
        .await
        .unwrap();
    // Unreadable and so not removable, whoever runs the test but root.
    let sealed = dir.path().join("sealed");
    // On both sides of it, in whichever order they are read.
    let removable = ["before", "after"].map(|name| dir.path().join(name));
    std::fs::write(&removable[0], "x").unwrap();
    std::fs::create_dir(&sealed).unwrap();
    std::fs::write(sealed.join("file"), "x").unwrap();
    std::fs::write(&removable[1], "x").unwrap();
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&sealed).is_ok() {
        println!("running as root; skipping");
        return;
    }

    let error = dir.remove().await.unwrap_err();
    assert!(
        matches!(&error, ScratchError::Remove { path, .. } if path == &dir.path().display().to_string()),
        "{error}"
    );
    assert!(removable.iter().all(|path| !path.exists()));
    let lock = File::open(dir.path().join(LOCK_FILE_NAME)).unwrap();
    assert!(lock.try_lock().is_ok());
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_link_in_the_tree_is_removed_but_not_followed() {
    let data = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("keep"), "x").unwrap();
    std::fs::set_permissions(outside.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let dir = DeploymentScratchRoot::new(data.path())
        .create_dir(1, false)
        .await
        .unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();

    dir.remove().await.unwrap();
    assert!(outside.path().join("keep").exists());
    assert_eq!(mode(outside.path()), 0o555);
    std::fs::set_permissions(outside.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn the_keep_flag_leaves_directories_on_disk() {
    let data = tempfile::tempdir().unwrap();
    let root = DeploymentScratchRoot::new(data.path());
    let dir = root.create_dir(1, true).await;
    let dir = dir.unwrap();
    assert!(dir.is_kept());
    let path = dir.path().to_path_buf();
    dir.remove().await.unwrap();
    assert!(path.exists());
    drop(dir);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(path.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn the_lock_is_held_exactly_as_long_as_the_directory_is_in_use() {
    let data = tempfile::tempdir().unwrap();
    let dir = DeploymentScratchRoot::new(data.path())
        .create_dir(1, false)
        .await
        .unwrap();
    let lock = File::open(dir.path().join(LOCK_FILE_NAME)).unwrap();
    assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));

    // What a killed process leaves: the directory without its owner.
    let held = dir.take().unwrap();
    drop(held);
    assert!(lock.try_lock().is_ok());
}

/// Whatever is in the place of the directory, or of the root, by the time the
/// deployment ends.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn only_the_directory_that_was_created_is_removed() {
    for link in [true, false] {
        for swap_root in [true, false] {
            let data = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let root = DeploymentScratchRoot::new(data.path());
            let dir = root.create_dir(1, false).await.unwrap();
            let (created, name) = (dir.path(), dir.path().file_name().unwrap());
            std::fs::create_dir(outside.path().join(name)).unwrap();
            for directory in [outside.path().to_path_buf(), outside.path().join(name)] {
                std::fs::write(directory.join("keep"), "x").unwrap();
            }
            let swapped = if swap_root {
                created.parent().unwrap()
            } else {
                created
            };
            std::fs::rename(swapped, data.path().join("moved")).unwrap();
            if link {
                std::os::unix::fs::symlink(outside.path(), swapped).unwrap();
            } else {
                std::fs::create_dir_all(created).unwrap();
                std::fs::write(created.join("keep"), "x").unwrap();
            }
            let error = dir.remove().await.unwrap_err();
            let expected = matches!(
                error,
                ScratchError::Replaced { .. } | ScratchError::Remove { .. }
            );
            assert!(expected, "{error}");
            assert!(outside.path().join("keep").exists());
            assert!(outside.path().join(name).join("keep").exists());
            assert!(link || created.join("keep").exists());
            assert!(data.path().join("moved").exists());
        }
    }
}

/// Not even the right directory, once it is in another root.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn nothing_is_removed_from_another_root() {
    let data = tempfile::tempdir().unwrap();
    let root = DeploymentScratchRoot::new(data.path());
    let dir = root.create_dir(1, false).await.unwrap();
    let moved = data.path().join("moved");
    std::fs::rename(root.path(), &moved).unwrap();
    std::fs::create_dir(root.path()).unwrap();
    std::fs::rename(moved.join(dir.path().file_name().unwrap()), dir.path()).unwrap();
    let error = dir.remove().await.unwrap_err();
    assert!(matches!(error, ScratchError::Replaced { .. }), "{error}");
    assert!(dir.path().exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_directory_that_is_gone_is_removed() {
    let data = tempfile::tempdir().unwrap();
    let root = DeploymentScratchRoot::new(data.path());
    let dir = root.create_dir(1, false).await.unwrap();
    std::fs::remove_dir_all(dir.path()).unwrap();
    dir.remove().await.unwrap();
    let dir = root.create_dir(1, false).await.unwrap();
    std::fs::remove_dir_all(root.path()).unwrap();
    dir.remove().await.unwrap();
}

/// The runtime drops what it has not started when it shuts down.
#[test]
#[serial_test::serial(deployment_temp_dir_env_var)]
fn a_removal_that_never_ran_is_done_when_the_runtime_shuts_down() {
    for explicit in [false, true] {
        let data = tempfile::tempdir().unwrap();
        let root = DeploymentScratchRoot::new(data.path());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let dir = runtime.block_on(root.create_dir(1, false)).unwrap();
        let path = dir.path().to_path_buf();
        std::fs::write(path.join("file"), "x").unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        runtime.spawn_blocking(move || wait.recv());
        if explicit {
            runtime.block_on(async {
                let mut removing = std::pin::pin!(dir.remove());
                let first = std::future::poll_fn(|context| {
                    std::task::Poll::Ready(removing.as_mut().poll(context))
                });
                assert!(first.await.is_pending());
            });
            assert!(dir.take().is_none(), "it has begun");
        } else {
            let _entered = runtime.enter();
            drop(dir);
        }
        assert!(path.exists(), "it waits for the only thread");
        runtime.shutdown_background();
        drop(release);
        for _ in 0..200 {
            if !path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!path.exists(), "{explicit}");
    }
}

/// Something wrote to it after it was emptied.
#[test]
fn a_directory_that_stays_keeps_its_lock_file() {
    let data = tempfile::tempdir().unwrap();
    let dir = create_dir(data.path(), 1, false).unwrap();
    let mut held = dir.take().unwrap();
    let root = Dir::open_path(data.path()).unwrap();
    let created = root.open(&held.name).unwrap();
    std::fs::write(dir.path().join("late"), "x").unwrap();
    // Every time: it is tried again, and is in use until then.
    for _ in 0..2 {
        assert!(held.remove_empty(&root, &created).is_err());
        let lock = File::open(dir.path().join(LOCK_FILE_NAME)).unwrap();
        assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
        let info: serde_json::Value = serde_json::from_reader(lock).unwrap();
        assert_eq!(info["deployment_id"], 1);
        assert!(dir.path().join("late").exists());
    }
    held.remove().unwrap();
    assert!(!dir.path().exists());
}

/// The lock is made in the directory that was created, whatever is in its
/// place by then.
#[test]
fn the_lock_is_not_made_by_path() {
    let data = tempfile::tempdir().unwrap();
    let path = data.path().join("created");
    std::fs::create_dir(&path).unwrap();
    let created = Dir::open_path(&path).unwrap();
    let moved = data.path().join("moved");
    std::fs::rename(&path, &moved).unwrap();
    std::fs::create_dir(&path).unwrap();
    let lock = lock_new_dir(&created, &path, 1).unwrap();
    drop(lock);
    assert!(moved.join(LOCK_FILE_NAME).exists());
    assert!(!path.join(LOCK_FILE_NAME).exists());
    assert!(lock_new_dir(&created, &path, 1).is_err(), "it is not new");
}

/// Giving a directory away takes root.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_root_of_another_user_is_refused() {
    let data = tempfile::tempdir().unwrap();
    let root = DeploymentScratchRoot::new(data.path());
    root.create_dir(1, false)
        .await
        .unwrap()
        .remove()
        .await
        .unwrap();
    if std::os::unix::fs::lchown(root.path(), Some(4242), None).is_err() {
        super::cannot_run_without_root("not running as root");
        return;
    }
    let error = root.create_dir(1, false).await.unwrap_err();
    assert!(
        matches!(error, ScratchError::RootOfAnotherUser { owner: 4242, .. }),
        "{error}"
    );
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn nothing_is_removed_by_path() {
    let here = include_str!("mod.rs");
    for word in [
        "fs::remove_dir",
        "fs::remove_file",
        "remove_dir_all",
        "remove_tree",
    ] {
        assert!(!here.contains(word), "mod.rs has '{word}'");
    }
}

#[test]
fn times_before_1970_are_kept() {
    let epoch = SystemTime::UNIX_EPOCH;
    let data = tempfile::tempdir().unwrap();
    let file = File::create(data.path().join("file")).unwrap();
    for (time, sign) in [(1500, false), (2000, false), (1500, true), (2000, true)] {
        let time = Duration::from_millis(time);
        let time = if sign { epoch - time } else { epoch + time };
        file.set_modified(time).unwrap();
        let dir = Dir::open_path(data.path()).unwrap();
        assert_eq!(dir.stat(OsStr::new("file")).unwrap().modified, time);
    }
}
