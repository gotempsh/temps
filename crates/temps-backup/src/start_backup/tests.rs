// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use temps_test_utils::TestDatabase;

/// Contents a dump writes with escapes.
const ODD: &str = "a tab\\ta line\\n\\\\. and a backslash \\\\ and \"quotes\"";

#[test]
fn only_an_address_of_this_machine_or_a_container_is_not_external() {
    for (url, external) in [
        ("postgres://temps:pw@localhost:5432/temps", false),
        ("postgres://temps:pw@127.0.0.1/temps", false),
        ("postgres://temps:pw@[::1]/temps", false),
        ("postgres://temps:pw@postgres/temps", false),
        ("postgres://temps:pw@host.docker.internal/temps", false),
        ("postgres:///temps?host=/run/postgresql", false),
        ("postgres://temps:pw@10.0.0.4/temps", true),
        ("postgres://temps:pw@db.example.com/temps", true),
    ] {
        assert_eq!(is_external(url), external, "{url}");
    }
}

/// A database, and what makes and reads dumps; `None` where one is missing.
async fn database() -> Option<TestDatabase> {
    let database = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no database and no container runtime: {error:#}");
            return None;
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    };
    let backup = StartBackup::new(
        database.connection_arc(),
        database.database_url.clone(),
        None,
    );
    match backup.tools().await {
        Ok((_, Tools::Host { .. })) => Some(database),
        Ok((_, Tools::Docker { image, .. })) => {
            match crate::engines::image_pull::ensure_image_pulled_v2(&image, "test").await {
                Ok(_) => Some(database),
                Err(error) => {
                    println!("Skipping: {image} cannot be fetched: {error}");
                    None
                }
            }
        }
        Err(error) => {
            println!("Skipping: nothing to dump with: {error}");
            None
        }
    }
}

fn files(directory: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(FILE_PREFIX))
        .collect()
}

#[tokio::test]
async fn the_dump_holds_every_sealed_value_while_the_server_goes_on_writing() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    for statement in [
        "INSERT INTO settings (id, data, created_at, updated_at) VALUES \
         (1, '{\"dns_provider\": {\"cloudflare_api_key\": \"sealed\"}}', now(), now()) \
         ON CONFLICT (id) DO UPDATE SET data = excluded.data"
            .to_string(),
        "INSERT INTO analytics_identity_salts (day, salt) \
         SELECT '2020-01-01'::date + n, 'salt ' || n FROM generate_series(1, 5000) n"
            .to_string(),
        format!(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2019-01-01', E'{}')",
            ODD
        ),
        "INSERT INTO encryption_start_backups (id, state, host, path) \
         VALUES (gen_random_uuid(), 'running', 'here', '/a/file')"
            .to_string(),
    ] {
        database
            .execute_sql(&statement)
            .await
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
    let data_dir = tempfile::tempdir().unwrap();
    let backup = StartBackup::new(
        db.clone(),
        database.database_url.clone(),
        Some(data_dir.path().to_path_buf()),
    );
    let directory = data_dir.path().join(DIRECTORY);
    let plan = backup.plan().await.unwrap();
    assert!(plan.needed > RESERVE, "{plan:?}");
    assert!(plan.free.is_some());
    assert_eq!(plan.directory, directory.display().to_string());
    assert!(!directory.exists(), "looking at it makes nothing");

    let writer = tokio::spawn({
        let db = db.clone();
        async move {
            for number in 0..100_000 {
                db.execute_unprepared(&format!(
                    "INSERT INTO analytics_identity_salts (day, salt) \
                     VALUES ('2040-01-01'::date + {number}, 'later'); \
                     UPDATE analytics_identity_salts SET salt = 'changed {number}' \
                     WHERE day = '2020-01-02'"
                ))
                .await
                .unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
    });
    let made = backup.make("whole").await;
    writer.abort();
    let made = made.unwrap();
    assert_eq!(made.path, backup.path("whole"));
    assert_eq!(files(&directory), ["temps-before-data-keys-whole.dump"]);
    assert_eq!(
        made.size,
        std::fs::metadata(&made.path).unwrap().len(),
        "{made:?}"
    );
    // The settings, 5001 salts, and what the writer had by then.
    assert!(made.sealed_values >= 5_002, "{made:?}");
    assert!(made.rows > made.sealed_values);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(Path::new(&made.path)), 0o600);
        assert_eq!(mode(&directory), 0o700);
    }

    // Every table with registered values is in it, whatever is left out, and the
    // record of the backup is not.
    let (_, tools) = backup.tools().await.unwrap();
    let found = backup
        .read_back(&tools, Path::new(&made.path))
        .await
        .unwrap();
    let missing: Vec<String> = contents::tables_with_values()
        .into_iter()
        .filter(|table| !found.has(&format!("public.{table}")))
        .collect();
    assert_eq!(missing, Vec::<String>::new());
    assert!(!found.has(&format!("public.{RECORDS}")));

    // One that lost its end is noticed.
    let whole = std::fs::read(&made.path).unwrap();
    let cut = directory.join("cut.dump");
    std::fs::write(&cut, &whole[..whole.len() - whole.len() / 4]).unwrap();
    let outcome = backup.read_back(&tools, &cut).await;
    assert!(
        matches!(outcome, Err(BackupError::Differs { .. })),
        "it is not whole"
    );

    backup.delete(&made.path).await.unwrap();
    assert_eq!(files(&directory), Vec::<String>::new());
    // One that is gone already is fine.
    backup.delete(&made.path).await.unwrap();
}

#[tokio::test]
async fn a_dump_that_fails_leaves_nothing_behind() {
    let Some(database) = database().await else {
        return;
    };
    let data_dir = tempfile::tempdir().unwrap();
    let directory = data_dir.path().join(DIRECTORY);
    let backup = |url: &str, data_dir: Option<&Path>| {
        StartBackup::new(
            database.connection_arc(),
            url.to_string(),
            data_dir.map(Path::to_path_buf),
        )
    };
    // Nothing listens there.
    let error = backup(
        "postgres://temps:hunter2@127.0.0.1:9/temps",
        Some(data_dir.path()),
    )
    .make("failed")
    .await
    .unwrap_err();
    assert!(
        matches!(
            error,
            BackupError::Failed {
                external: false,
                ..
            }
        ),
        "{error}"
    );
    assert!(!error.to_string().contains("hunter2"), "{error}");
    assert!(!error.allows_own());
    assert_eq!(files(&directory), Vec::<String>::new());

    let error = backup(&database.database_url, None)
        .plan()
        .await
        .unwrap_err();
    assert!(matches!(error, BackupError::NotPossible { .. }));
    assert!(error.allows_own());
}

#[tokio::test]
async fn what_an_interrupted_backup_left_goes_unless_one_is_being_made() {
    let data_dir = tempfile::tempdir().unwrap();
    let directory = data_dir.path().join(DIRECTORY);
    let backup = StartBackup::new(
        Arc::new(sea_orm::DatabaseConnection::Disconnected),
        String::new(),
        Some(data_dir.path().to_path_buf()),
    );
    // Without a directory there is nothing to do, and none is made.
    backup.remove_leftovers().await;
    assert!(!directory.exists());

    prepare_directory(&directory).unwrap();
    let write = || {
        for name in ["kept.dump", "one.dump.partial", "two.dump.partial.tar"] {
            std::fs::write(directory.join(format!("{FILE_PREFIX}{name}")), "x").unwrap();
        }
        std::fs::write(directory.join("something else.partial"), "x").unwrap();
    };
    write();
    let running = acquire_backup_lock(&directory).unwrap();
    backup.remove_leftovers().await;
    assert_eq!(files(&directory).len(), 3);
    drop(running);
    backup.remove_leftovers().await;
    assert_eq!(files(&directory), [format!("{FILE_PREFIX}kept.dump")]);
    assert!(directory.join("something else.partial").exists());
}
