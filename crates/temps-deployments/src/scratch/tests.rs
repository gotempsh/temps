// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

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
    assert_eq!(DirName::parse(name).unwrap().deployment_id, 7);
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_loose_root_is_made_private_again() {
    let data = tempfile::tempdir().unwrap();
    let root = DeploymentScratchRoot::new(data.path());
    std::fs::create_dir(root.path()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o777)).unwrap();

    let _dir = root.create(1).await.unwrap();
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
    let first = root.create(100).await.unwrap();
    let second = root.create(100).await.unwrap();
    assert_ne!(first.path(), second.path());
    first.remove().await.unwrap();
    assert!(second.path().is_dir());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn remove_deletes_the_tree_once() {
    let data = tempfile::tempdir().unwrap();
    let dir = DeploymentScratchRoot::new(data.path())
        .create(1)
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
        .create(1)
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
        .create(1)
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
        .create(1)
        .await
        .unwrap();
    // Unreadable and so not removable, whoever runs the test but root.
    let sealed = dir.path().join("sealed");
    std::fs::create_dir(&sealed).unwrap();
    std::fs::write(sealed.join("file"), "x").unwrap();
    std::fs::write(dir.path().join("removable"), "x").unwrap();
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
    assert!(!dir.path().join("removable").exists(), "the rest is freed");
    assert!(matches!(lock_existing(dir.path()), LockState::Acquired(_)));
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
        .create(1)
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
    // SAFETY: serialized with every test that reads or writes this variable.
    unsafe {
        std::env::set_var("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES", "1");
    }
    let dir = root.create(1).await;
    // SAFETY: see above.
    unsafe {
        std::env::remove_var("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES");
    }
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
        .create(1)
        .await
        .unwrap();
    assert!(matches!(lock_existing(dir.path()), LockState::Held));

    // What a killed process leaves: the directory without its owner.
    let held = dir.take().unwrap();
    drop(held);
    assert!(matches!(lock_existing(dir.path()), LockState::Acquired(_)));
}

#[test]
fn a_lock_that_is_a_link_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(lock_existing(dir.path()), LockState::Missing));
    let target = dir.path().join("target");
    std::fs::write(&target, "").unwrap();
    std::os::unix::fs::symlink(&target, dir.path().join(LOCK_FILE_NAME)).unwrap();
    assert!(matches!(lock_existing(dir.path()), LockState::Unknown(_)));
}

#[test]
fn only_scratch_directories_of_the_root_are_removed() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("deployment-1-1700000000-0123456789ab");
    std::fs::create_dir_all(nested.join("deployment-2-1700000000-0123456789ab")).unwrap();
    std::fs::create_dir(root.path().join("plugins")).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere
        .path()
        .join("deployment-3-1700000000-0123456789ab");
    std::fs::create_dir(&outside).unwrap();

    for path in [
        root.path().to_path_buf(),
        root.path().join("plugins"),
        root.path().join("deployment-1"),
        root.path().join("deployment-1-1700000000-0123456789ab/.."),
        nested.join("deployment-2-1700000000-0123456789ab"),
        outside.clone(),
    ] {
        let error = remove_scratch_dir(root.path(), &path).unwrap_err();
        assert!(
            matches!(error, ScratchError::OutsideRoot { .. }),
            "{}: {error}",
            path.display()
        );
    }
    assert!(nested.join("deployment-2-1700000000-0123456789ab").exists());
    assert!(outside.exists());

    remove_scratch_dir(root.path(), &nested).unwrap();
    assert!(!nested.exists());
    remove_scratch_dir(root.path(), &nested).unwrap();
}

#[test]
fn directory_names_are_matched_exactly() {
    let parsed = DirName::parse("deployment-42-1700000000-0123456789ab").unwrap();
    assert_eq!(
        (parsed.deployment_id, parsed.created_at_unix),
        (42, 1_700_000_000)
    );
    // Before the nonce was added.
    assert!(DirName::parse("deployment-42-1700000000").is_some());

    for name in [
        "",
        "deployment-",
        "deployment-42",
        "deployment-42-",
        "deployment-42-1700000000-",
        "deployment-42-1700000000-0123456789a",
        "deployment-42-1700000000-0123456789abc",
        "deployment-42-1700000000-0123456789AB",
        "deployment-42-1700000000-0123456789ab-x",
        "deployment-042-1700000000",
        "deployment-+42-1700000000",
        "deployment--42-1700000000",
        "deployment-42-17000000x0",
        "deployment-99999999999-1700000000",
        "my-deployment-42-1700000000",
        "deployment-42-1700000000 ",
    ] {
        assert!(DirName::parse(name).is_none(), "{name:?}");
    }
}

#[test]
fn a_link_in_place_of_the_directory_is_not_followed() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("keep"), "x").unwrap();
    let data = tempfile::tempdir().unwrap();
    let link = data.path().join("deployment-1-1700000000-0123456789ab");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    let error = remove_tree(&link).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
    let error = remove_scratch_dir(data.path(), &link).unwrap_err();
    assert!(matches!(error, ScratchError::Remove { .. }), "{error}");
    assert!(outside.path().join("keep").exists());
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
}
