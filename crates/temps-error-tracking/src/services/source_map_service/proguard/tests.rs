// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! ProGuard deobfuscation: a synthetic obfuscated Android crash, the marker
//! a missing mapping leaves, and the upload through staged chunks.

use super::mapping::tests::MAPPING;
use super::*;
use serde_json::json;

const BUILD_UUID: &str = "5b3c1f0e-8d2a-4e61-9c7b-2a4f6e8d0c13";

/// A crash as an Android SDK sends it from an R8-minified build.
fn obfuscated_event() -> Value {
    json!({
        "platform": "java",
        "exception": {"values": [{
            "type": "c",
            "module": "a",
            "value": "Card declined",
            "stacktrace": {"frames": [
                {"module": "android.app.Activity", "function": "performCreate",
                 "filename": "Activity.java", "lineno": 8000},
                {"module": "a.a", "function": "onCreate", "filename": "SourceFile",
                 "lineno": 5, "in_app": true}
            ]}
        }]},
        "threads": {"values": [{"id": 1, "stacktrace": {"frames": [
            {"module": "a.a", "function": "b", "filename": "SourceFile", "lineno": 2}
        ]}}]},
        "debug_meta": {"images": [
            {"type": "sourcemap", "code_file": "app.js", "debug_id": "00112233-4455-4677-8899-aabbccddeeff"},
            {"type": "proguard", "uuid": BUILD_UUID}
        ]}
    })
}

fn mapping() -> Arc<ProguardMapping> {
    Arc::new(ProguardMapping::parse(MAPPING.to_string()).expect("mapping"))
}

#[test]
fn an_obfuscated_android_stack_is_deobfuscated_with_inlined_frames() {
    let mut event = obfuscated_event();
    assert!(deobfuscate_event(&mut event, &[mapping()]));

    let exception = &event["exception"]["values"][0];
    assert_eq!(exception["type"], "PaymentFailed");
    assert_eq!(exception["module"], "com.example.shop");
    let frames = exception["stacktrace"]["frames"]
        .as_array()
        .expect("frames");
    assert_eq!(frames.len(), 3, "the inlined call is its own frame");
    // A platform frame is left as it is.
    assert_eq!(frames[0]["module"], "android.app.Activity");
    assert_eq!(frames[0]["lineno"], 8000);
    // Outermost first: onCreate, then the Cart.total it inlined.
    assert_eq!(frames[1]["module"], "com.example.shop.CheckoutActivity");
    assert_eq!(frames[1]["function"], "onCreate");
    assert_eq!(frames[1]["lineno"], 24);
    assert_eq!(frames[1]["filename"], "CheckoutActivity.kt");
    assert_eq!(frames[1]["in_app"], true);
    assert_eq!(frames[2]["module"], "com.example.shop.Cart");
    assert_eq!(frames[2]["function"], "total");
    assert_eq!(frames[2]["lineno"], 41);
    assert_eq!(frames[2]["filename"], "Cart.kt");

    let thread = &event["threads"]["values"][0]["stacktrace"]["frames"][0];
    assert_eq!(thread["function"], "submit");
    assert_eq!(thread["lineno"], 51);
}

#[test]
fn the_build_uuids_are_read_from_debug_meta() {
    assert_eq!(
        proguard_uuids(&obfuscated_event()),
        vec![parse_uuid(BUILD_UUID).expect("uuid")]
    );
    let other = json!({"debug_meta": {"images": [
        {"type": "proguard", "debug_id": BUILD_UUID},
        {"type": "proguard", "uuid": BUILD_UUID},
        {"type": "proguard", "uuid": "not-a-uuid"},
        {"type": "proguard", "uuid": "00000000-0000-0000-0000-000000000000"}
    ]}});
    assert_eq!(proguard_uuids(&other).len(), 1);
    assert!(proguard_uuids(&json!({})).is_empty());
}

#[test]
fn a_missing_mapping_is_said_on_the_frames_it_would_have_mapped() {
    let mut event = obfuscated_event();
    let uuid = parse_uuid(BUILD_UUID).expect("uuid");
    mark_missing(&mut event, &[uuid]);
    let frames = &event["exception"]["values"][0]["stacktrace"]["frames"];
    assert!(
        frames[0].get("symbolication_error").is_none(),
        "a platform frame is not obfuscated"
    );
    let error = &frames[1]["symbolication_error"];
    assert_eq!(error["reason"], "missing_proguard_mapping");
    assert_eq!(error["source_map"], format!("proguard:{BUILD_UUID}"));
    assert_eq!(error["setup_path"], SETUP_PATH);
    assert!(error["detail"]
        .as_str()
        .is_some_and(|detail| detail.contains(BUILD_UUID) && detail.contains("upload-proguard")));
    // The frame itself is left as it came.
    assert_eq!(frames[1]["function"], "onCreate");
}

#[test]
fn a_frame_of_a_class_the_mapping_does_not_know_is_left_alone() {
    let mut frames = vec![
        json!({"module": "x.y", "function": "a", "lineno": 1}),
        json!({"function": "noModule"}),
        json!("not an object"),
    ];
    let before = frames.clone();
    deobfuscate_frames(&mut frames, &[mapping()]);
    assert_eq!(frames, before);
    // A known class whose method is not mapped keeps the method, and gets
    // its class name back.
    let mut frames = vec![json!({"module": "a.b", "function": "zz", "lineno": 1})];
    deobfuscate_frames(&mut frames, &[mapping()]);
    assert_eq!(frames[0]["module"], "com.example.shop.Cart");
    assert_eq!(frames[0]["function"], "zz");
}

mod database {
    use super::*;
    use crate::services::error_tracking_service::ErrorTrackingService;
    use crate::services::types::{CreateErrorEventData, ExceptionData};
    use sea_orm::{ActiveModelTrait, Set};

    async fn project(db: &sea_orm::DatabaseConnection) -> i32 {
        temps_entities::projects::ActiveModel {
            name: Set("Synthetic android".into()),
            slug: Set(format!("synthetic-android-{}", uuid::Uuid::new_v4())),
            repo_name: Set("synthetic".into()),
            repo_owner: Set("synthetic".into()),
            directory: Set("/synthetic".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("project")
        .id
    }

    fn sha1(data: &[u8]) -> String {
        sha1_smol::Sha1::from(data).digest().to_string()
    }

    #[tokio::test]
    async fn a_mapping_assembled_from_chunks_deobfuscates_the_next_crash() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard upload test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard upload test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = project(db.as_ref()).await;
        let maps = Arc::new(SourceMapService::new(db.clone()));
        let tracking = ErrorTrackingService::new(db.clone());
        tracking.set_source_map_service(maps.clone());
        let event = || {
            let raw = obfuscated_event();
            let stack = raw["exception"]["values"][0]["stacktrace"].clone();
            CreateErrorEventData {
                project_id: project,
                source: Some("sentry".into()),
                raw_sentry_event: Some(raw),
                exception_type: Some("c".into()),
                exception_value: Some("Card declined".into()),
                stack_trace: Some(stack.clone()),
                exceptions: vec![ExceptionData {
                    exception_type: "c".into(),
                    exception_value: Some("Card declined".into()),
                    stack_trace: Some(stack),
                    mechanism: None,
                    module: Some("a".into()),
                    thread_id: None,
                }],
                ..Default::default()
            }
        };

        // Before the upload: the crash says which mapping is missing.
        let mut before = event();
        maps.symbolicate_error_event(&mut before)
            .await
            .expect("symbolicate");
        assert_eq!(before.exception_type.as_deref(), Some("c"));
        assert_eq!(
            before.raw_sentry_event.as_ref().expect("raw")["exception"]["values"][0]["stacktrace"]
                ["frames"][1]["symbolication_error"]["reason"],
            "missing_proguard_mapping"
        );

        let data = MAPPING.as_bytes().to_vec();
        let checksum = sha1(&data);
        let assemble = |chunks: Vec<String>| {
            maps.assemble_proguard(
                project,
                checksum.clone(),
                "proguard/mapping.txt".into(),
                Some(BUILD_UUID.into()),
                chunks,
            )
        };
        let missing = assemble(vec![checksum.clone()]).await.expect("assemble");
        assert_eq!(missing.state, "not_found");
        assert_eq!(missing.missing_chunks, vec![checksum.clone()]);

        maps.stage_artifact_chunks(project, vec![(checksum.clone(), data.clone())])
            .await
            .expect("stage");
        let stored = assemble(vec![checksum.clone()]).await.expect("assemble");
        assert_eq!(stored.state, "ok", "{stored:?}");
        let dif = stored.dif.expect("dif");
        assert_eq!(dif.uuid, BUILD_UUID);
        assert_eq!(dif.sha1, checksum);

        // The negative cache entry was dropped by the upload: the very
        // next crash is deobfuscated, and so is a fresh service reading
        // the stored mapping.
        for service in [maps.clone(), Arc::new(SourceMapService::new(db.clone()))] {
            let mut after = event();
            service
                .symbolicate_error_event(&mut after)
                .await
                .expect("symbolicate");
            assert_eq!(after.exception_type.as_deref(), Some("PaymentFailed"));
            assert_eq!(
                after.exceptions[0].module.as_deref(),
                Some("com.example.shop")
            );
            let frames = &after.exceptions[0].stack_trace.as_ref().expect("stack")["frames"];
            assert_eq!(frames[2]["function"], "total");
        }

        // Ingest stores the deobfuscated crash.
        let group = tracking.process_error_event(event()).await.expect("ingest");
        let (events, _) = tracking
            .crud
            .list_error_events(group, project, None, None)
            .await
            .expect("events");
        assert_eq!(events[0].exception_type, "PaymentFailed", "{:?}", events[0]);

        // Not a mapping: the file is refused with the reason.
        let text = b"just some text\n".to_vec();
        let text_checksum = sha1(&text);
        maps.stage_artifact_chunks(project, vec![(text_checksum.clone(), text)])
            .await
            .expect("stage");
        let refused = maps
            .assemble_proguard(
                project,
                text_checksum.clone(),
                "notes.txt".into(),
                None,
                vec![text_checksum],
            )
            .await
            .expect("assemble");
        assert_eq!(refused.state, "error");
        assert!(refused
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("not a ProGuard or R8 mapping")));
        let bad_uuid = maps
            .assemble_proguard(
                project,
                checksum.clone(),
                "mapping.txt".into(),
                Some("not-a-uuid".into()),
                vec![checksum.clone()],
            )
            .await
            .expect("assemble");
        assert_eq!(bad_uuid.state, "error");
        let invalid = maps
            .assemble_proguard(project, "short".into(), "m".into(), None, vec![])
            .await
            .expect_err("bad request");
        assert!(matches!(
            invalid,
            ArtifactUploadError::Invalid { project_id, .. } if project_id == project
        ));
    }

    /// A crash that arrived before its mapping was uploaded is shown
    /// deobfuscated once the mapping is: the stored event is mapped when
    /// it is read, and its missing-mapping note goes.
    #[tokio::test]
    async fn a_crash_stored_before_its_mapping_is_deobfuscated_when_read() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard late mapping test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard late mapping test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = project(db.as_ref()).await;
        let maps = Arc::new(SourceMapService::new(db.clone()));
        let tracking = ErrorTrackingService::new(db.clone());
        tracking.set_source_map_service(maps.clone());
        let raw = obfuscated_event();
        let stack = raw["exception"]["values"][0]["stacktrace"].clone();
        let crash = CreateErrorEventData {
            project_id: project,
            source: Some("sentry".into()),
            raw_sentry_event: Some(raw),
            exception_type: Some("c".into()),
            exception_value: Some("Card declined".into()),
            stack_trace: Some(stack.clone()),
            exceptions: vec![ExceptionData {
                exception_type: "c".into(),
                exception_value: Some("Card declined".into()),
                stack_trace: Some(stack),
                mechanism: None,
                module: Some("a".into()),
                thread_id: None,
            }],
            ..Default::default()
        };
        let group = tracking.process_error_event(crash).await.expect("ingest");
        let (events, _) = tracking
            .crud
            .list_error_events(group, project, None, None)
            .await
            .expect("events");
        let event_id = events[0].id;

        // Read before the upload: still obfuscated, and it says why.
        let before = tracking
            .get_error_event(event_id, group, project)
            .await
            .expect("read");
        assert_eq!(before.exception_type, "c");
        let frames = &before.data.as_ref().expect("data")["sentry"]["exception"]["values"][0]
            ["stacktrace"]["frames"];
        assert_eq!(
            frames[1]["symbolication_error"]["reason"],
            "missing_proguard_mapping"
        );

        maps.store_proguard_mapping(
            project,
            Some(parse_uuid(BUILD_UUID).expect("uuid")),
            "mapping.txt",
            MAPPING.as_bytes().to_vec(),
        )
        .await
        .expect("store")
        .expect("a mapping");

        for after in [
            tracking
                .get_error_event(event_id, group, project)
                .await
                .expect("read"),
            tracking
                .list_error_events_filtered(group, project, None, None, &Default::default())
                .await
                .expect("list")
                .0
                .remove(0),
        ] {
            assert_eq!(after.exception_type, "PaymentFailed");
            let stack = after.stack_trace.as_ref().expect("stack");
            let frames = stack.as_array().expect("frames");
            assert_eq!(frames.len(), 3, "{stack}");
            assert_eq!(frames[2]["function"], "total");
            assert!(frames
                .iter()
                .all(|frame| frame.get("symbolication_error").is_none()));
            let exception = &after.data.as_ref().expect("data")["sentry"]["exception"]["values"][0];
            assert_eq!(exception["type"], "PaymentFailed");
            assert_eq!(exception["module"], "com.example.shop");
        }
    }

    #[tokio::test]
    async fn a_project_keeps_its_newest_mappings() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard retention test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard retention test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = project(db.as_ref()).await;
        let maps = SourceMapService::new(db.clone());
        for _ in 0..MAX_MAPPINGS_PER_PROJECT + 2 {
            maps.store_proguard_mapping(
                project,
                Some(uuid::Uuid::new_v4()),
                "mapping.txt",
                MAPPING.as_bytes().to_vec(),
            )
            .await
            .expect("store")
            .expect("a mapping");
        }
        // The same UUID again replaces its row.
        let derived = maps
            .store_proguard_mapping(project, None, "mapping.txt", MAPPING.as_bytes().to_vec())
            .await
            .expect("store")
            .expect("a mapping");
        assert_eq!(
            derived.uuid,
            mapping::mapping_uuid(MAPPING.as_bytes()).to_string()
        );
        let count = db
            .query_one(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT count(*) AS n FROM proguard_mappings WHERE project_id = $1",
                [project.into()],
            ))
            .await
            .expect("count")
            .expect("row")
            .try_get::<i64>("", "n")
            .expect("n");
        assert_eq!(count, MAX_MAPPINGS_PER_PROJECT);
    }
}
