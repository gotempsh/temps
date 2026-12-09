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

/// The UUID of a second build artifact, such as a feature module's
/// mapping.
const FEATURE_UUID: &str = "8e0f2a4c-6b1d-4f39-a2c5-7d9e1b3f5a60";

/// A feature module's mapping.
const FEATURE_MAPPING: &str = "\
# compiler: R8
com.example.wishlist.WishlistFragment -> b.a:
# {\"id\":\"sourceFile\",\"fileName\":\"WishlistFragment.kt\"}
    1:2:void add(long):30:31 -> a
";

/// A mapping of neither build.
const UNRELATED_UUID: &str = "1d2c3b4a-5f6e-4d7c-8b9a-0f1e2d3c4b5a";
const UNRELATED_MAPPING: &str = "\
# compiler: R8
com.example.other.Unrelated -> z.z:
    1:1:void run():10:10 -> a
";

/// A crash through the app and a feature module, built with two mappings.
fn two_mapping_event() -> Value {
    json!({
        "platform": "java",
        "exception": {"values": [{
            "type": "c",
            "module": "a",
            "value": "Card declined",
            "stacktrace": {"frames": [
                {"module": "android.app.Activity", "function": "performCreate",
                 "filename": "Activity.java", "lineno": 8000},
                {"module": "b.a", "function": "a", "filename": "SourceFile", "lineno": 1},
                {"module": "a.a", "function": "onCreate", "filename": "SourceFile",
                 "lineno": 5, "in_app": true}
            ]}
        }]},
        "debug_meta": {"images": [
            {"type": "proguard", "uuid": BUILD_UUID},
            {"type": "proguard", "uuid": FEATURE_UUID}
        ]}
    })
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
    // Cart.total was inlined into onCreate; onCreate is a real frame.
    assert_eq!(frames[2]["inlined"], true);
    assert!(frames[1].get("inlined").is_none());
    assert!(frames[0].get("inlined").is_none());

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

/// A note names every mapping it waits for; one of them arriving takes
/// only that one out, and the frame keeps waiting for the other.
/// The note names one missing mapping, or several, in plain English.
#[test]
fn the_missing_mapping_note_reads_right_for_one_mapping_or_several() {
    let uuid = |text: &str| parse_uuid(text).expect("uuid");
    let detail = |missing: &[uuid::Uuid]| {
        missing_note(missing)["detail"]
            .as_str()
            .expect("detail")
            .to_string()
    };
    assert!(detail(&[uuid(BUILD_UUID)]).starts_with(&format!(
        "No ProGuard mapping with UUID {BUILD_UUID} was uploaded for this project."
    )));
    assert!(
        detail(&[uuid(BUILD_UUID), uuid(FEATURE_UUID)]).starts_with(&format!(
            "No ProGuard mappings with UUIDs {BUILD_UUID} and {FEATURE_UUID} were uploaded"
        ))
    );
    assert!(
        detail(&[uuid(BUILD_UUID), uuid(FEATURE_UUID), uuid(UNRELATED_UUID)]).starts_with(
            &format!(
                "No ProGuard mappings with UUIDs {BUILD_UUID}, {FEATURE_UUID} and \
                 {UNRELATED_UUID} were uploaded"
            )
        )
    );
}

#[test]
fn a_note_waiting_for_two_mappings_keeps_the_one_still_missing() {
    let build = parse_uuid(BUILD_UUID).expect("uuid");
    let feature = parse_uuid(FEATURE_UUID).expect("uuid");
    let mut event = json!({"stacktrace": {"frames": [
        {"module": "b.a", "function": "a", "lineno": 1}
    ]}});
    mark_missing(&mut event, &[build, feature]);
    assert_eq!(noted_uuids(&mut event), vec![build, feature]);

    // The app's mapping arrives; it does not know the frame.
    refresh_noted_frames(&mut event, &[(build, mapping())]);
    let frame = &event["stacktrace"]["frames"][0];
    assert_eq!(frame["module"], "b.a");
    assert_eq!(
        frame["symbolication_error"]["source_map"],
        format!("proguard:{FEATURE_UUID}")
    );

    let feature_mapping =
        Arc::new(ProguardMapping::parse(FEATURE_MAPPING.to_string()).expect("mapping"));
    refresh_noted_frames(&mut event, &[(feature, feature_mapping)]);
    let frame = &event["stacktrace"]["frames"][0];
    assert_eq!(frame["module"], "com.example.wishlist.WishlistFragment");
    assert_eq!(frame["function"], "add");
    assert!(frame.get("symbolication_error").is_none());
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

    /// The group of a crash stored before its mapping keeps the obfuscated
    /// title until the mapping arrives; then reading the group (or one of
    /// its events) renames it once to what the mapping says.
    #[tokio::test]
    async fn a_groups_obfuscated_title_is_replaced_once_its_mapping_arrives() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard group title test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard group title test setup failed: {error}"),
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

        let before = tracking
            .get_error_group(group, project)
            .await
            .expect("group");
        assert_eq!(before.title, "c: Card declined");
        assert_eq!(before.error_type, "c");

        maps.store_proguard_mapping(
            project,
            Some(parse_uuid(BUILD_UUID).expect("uuid")),
            "mapping.txt",
            MAPPING.as_bytes().to_vec(),
        )
        .await
        .expect("store")
        .expect("a mapping");

        let after = tracking
            .get_error_group(group, project)
            .await
            .expect("group");
        assert_eq!(after.title, "PaymentFailed: Card declined");
        assert_eq!(after.error_type, "PaymentFailed");
        let listed = tracking
            .crud
            .get_error_group(group, project)
            .await
            .expect("stored");
        assert_eq!(listed.title, "PaymentFailed: Card declined", "it is stored");

        // Reading again changes nothing, and a group renamed since (to
        // anything but the obfuscated type) is never renamed back.
        assert!(!tracking
            .crud
            .adopt_deobfuscated_type(project, group, "c", "Other")
            .await
            .expect("no-op"));
        let again = tracking
            .get_error_group(group, project)
            .await
            .expect("group");
        assert_eq!(again.title, "PaymentFailed: Card declined");
    }

    /// An obfuscated crash naming the mappings `uuids`, grouped under
    /// `grouping_key`.
    fn obfuscated_crash(
        project_id: i32,
        uuids: &[&str],
        grouping_key: &str,
    ) -> CreateErrorEventData {
        let mut raw = obfuscated_event();
        raw["debug_meta"]["images"] = Value::Array(
            uuids
                .iter()
                .map(|uuid| json!({"type": "proguard", "uuid": uuid}))
                .collect(),
        );
        let stack = raw["exception"]["values"][0]["stacktrace"].clone();
        CreateErrorEventData {
            project_id,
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
            grouping_key: Some(grouping_key.into()),
            ..Default::default()
        }
    }

    /// Uploading a mapping renames the stored groups waiting for it, so the
    /// issue list shows the real type before anyone opens an issue. A group
    /// renamed since, or one waiting for another build's mapping, keeps its
    /// name.
    #[tokio::test]
    async fn uploading_a_mapping_renames_the_groups_waiting_for_it() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard upload rename test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard upload rename test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = project(db.as_ref()).await;
        let maps = Arc::new(SourceMapService::new(db.clone()));
        let tracking = ErrorTrackingService::new(db.clone());
        tracking.set_source_map_service(maps.clone());

        let waiting = tracking
            .process_error_event(obfuscated_crash(project, &[BUILD_UUID], "waiting"))
            .await
            .expect("ingest");
        let waiting_too = tracking
            .process_error_event(obfuscated_crash(project, &[BUILD_UUID], "waiting-too"))
            .await
            .expect("ingest");
        let renamed_since = tracking
            .process_error_event(obfuscated_crash(project, &[BUILD_UUID], "renamed-since"))
            .await
            .expect("ingest");
        assert!(tracking
            .crud
            .adopt_deobfuscated_type(project, renamed_since, "c", "Other")
            .await
            .expect("rename"));
        let other_build = tracking
            .process_error_event(obfuscated_crash(project, &[UNRELATED_UUID], "other-build"))
            .await
            .expect("ingest");

        maps.store_proguard_mapping(
            project,
            Some(parse_uuid(BUILD_UUID).expect("uuid")),
            "mapping.txt",
            MAPPING.as_bytes().to_vec(),
        )
        .await
        .expect("store")
        .expect("a mapping");

        // The stored rows, as the list reads them: no group was opened.
        async fn stored(
            tracking: &ErrorTrackingService,
            group: i32,
            project: i32,
        ) -> (String, String) {
            let group = tracking
                .crud
                .get_error_group(group, project)
                .await
                .expect("group");
            (group.error_type, group.title)
        }
        assert_eq!(
            stored(&tracking, waiting, project).await,
            (
                "PaymentFailed".into(),
                "PaymentFailed: Card declined".into()
            )
        );
        // Both waiting groups are renamed by the same statement.
        assert_eq!(
            stored(&tracking, waiting_too, project).await,
            (
                "PaymentFailed".into(),
                "PaymentFailed: Card declined".into()
            )
        );
        assert_eq!(
            stored(&tracking, renamed_since, project).await,
            ("Other".into(), "Other: Card declined".into())
        );
        assert_eq!(
            stored(&tracking, other_build, project).await,
            ("c".into(), "c: Card declined".into())
        );
    }

    /// The frames of an event naming two mappings, with only the app's
    /// uploaded, by module and note.
    fn frames_of(
        event: &crate::services::types::ErrorEventDomain,
    ) -> Vec<(String, Option<String>)> {
        event.data.as_ref().expect("data")["sentry"]["exception"]["values"][0]["stacktrace"]
            ["frames"]
            .as_array()
            .expect("frames")
            .iter()
            .map(|frame| {
                (
                    frame["module"].as_str().expect("module").to_string(),
                    frame
                        .pointer("/symbolication_error/source_map")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                )
            })
            .collect()
    }

    /// A crash naming two mappings, with only the app's uploaded: the app's
    /// frames are mapped and the feature module's frame says its mapping is
    /// missing. An unrelated upload leaves that note; uploading the feature
    /// module's mapping finishes the stack and clears it, and the frames
    /// mapped before are left as they were.
    #[tokio::test]
    async fn a_partly_mapped_crash_is_finished_when_its_missing_mapping_arrives() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard partial mapping test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard partial mapping test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = project(db.as_ref()).await;
        let maps = Arc::new(SourceMapService::new(db.clone()));
        let tracking = ErrorTrackingService::new(db.clone());
        tracking.set_source_map_service(maps.clone());
        maps.store_proguard_mapping(
            project,
            Some(parse_uuid(BUILD_UUID).expect("uuid")),
            "mapping.txt",
            MAPPING.as_bytes().to_vec(),
        )
        .await
        .expect("store")
        .expect("a mapping");

        let raw = two_mapping_event();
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
        let missing_feature = Some(format!("proguard:{FEATURE_UUID}"));
        let partly = vec![
            ("android.app.Activity".to_string(), None),
            ("b.a".to_string(), missing_feature.clone()),
            ("com.example.shop.CheckoutActivity".to_string(), None),
            ("com.example.shop.Cart".to_string(), None),
        ];
        let read = tracking
            .get_error_event(event_id, group, project)
            .await
            .expect("read");
        assert_eq!(frames_of(&read), partly);
        assert_eq!(read.exception_type, "PaymentFailed");

        // Another build's mapping is no answer for this crash.
        maps.store_proguard_mapping(
            project,
            Some(parse_uuid(UNRELATED_UUID).expect("uuid")),
            "mapping.txt",
            UNRELATED_MAPPING.as_bytes().to_vec(),
        )
        .await
        .expect("store")
        .expect("a mapping");
        let read = tracking
            .get_error_event(event_id, group, project)
            .await
            .expect("read");
        assert_eq!(frames_of(&read), partly);

        maps.store_proguard_mapping(
            project,
            Some(parse_uuid(FEATURE_UUID).expect("uuid")),
            "mapping.txt",
            FEATURE_MAPPING.as_bytes().to_vec(),
        )
        .await
        .expect("store")
        .expect("a mapping");
        let read = tracking
            .get_error_event(event_id, group, project)
            .await
            .expect("read");
        assert_eq!(
            frames_of(&read),
            vec![
                ("android.app.Activity".to_string(), None),
                ("com.example.wishlist.WishlistFragment".to_string(), None),
                ("com.example.shop.CheckoutActivity".to_string(), None),
                ("com.example.shop.Cart".to_string(), None),
            ]
        );
        let stack = read.stack_trace.as_ref().expect("stack");
        let frames = stack.as_array().expect("frames");
        assert_eq!(frames[1]["function"], "add");
        assert_eq!(frames[1]["lineno"], 30);
        assert!(frames
            .iter()
            .all(|frame| frame.get("symbolication_error").is_none()));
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
        let mut stored = Vec::new();
        for _ in 0..MAX_MAPPINGS_PER_PROJECT + 2 {
            let uuid = uuid::Uuid::new_v4();
            maps.store_proguard_mapping(
                project,
                Some(uuid),
                "mapping.txt",
                MAPPING.as_bytes().to_vec(),
            )
            .await
            .expect("store")
            .expect("a mapping");
            stored.push(uuid);
        }
        // The two oldest were pruned, and this server stops using them too.
        for pruned in &stored[..2] {
            maps.proguard.mappings.run_pending_tasks().await;
            assert!(
                !maps.proguard.mappings.contains_key(&(project, *pruned)),
                "pruned mapping {pruned} is still cached"
            );
        }
        assert!(maps.proguard.mappings.contains_key(&(project, stored[2])));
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

    /// Two builds of one app can give the same obfuscated type different
    /// original classes. Reading the older crash must not name the group
    /// after its class: the group takes the newest crash's.
    #[tokio::test]
    async fn a_group_is_named_from_its_newest_crash_whichever_is_read() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard newest-crash title test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard newest-crash title test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = project(db.as_ref()).await;
        let maps = Arc::new(SourceMapService::new(db.clone()));
        let tracking = ErrorTrackingService::new(db.clone());
        tracking.set_source_map_service(maps.clone());

        const OLD_UUID: &str = "1d2e3f40-5a6b-4c7d-8e9f-0a1b2c3d4e5f";
        let old_mapping = MAPPING.replace(
            "com.example.shop.PaymentFailed -> a.c:",
            "com.example.shop.CardRejected -> a.c:",
        );
        let crash = |build: &str| {
            let mut raw = obfuscated_event();
            raw["debug_meta"]["images"][1]["uuid"] = json!(build);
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
        let group = tracking
            .process_error_event(crash(OLD_UUID))
            .await
            .expect("older crash");
        let same = tracking
            .process_error_event(crash(BUILD_UUID))
            .await
            .expect("newer crash");
        assert_eq!(group, same, "both crashes are one issue");
        for (uuid, text) in [(OLD_UUID, old_mapping.as_str()), (BUILD_UUID, MAPPING)] {
            maps.store_proguard_mapping(
                project,
                Some(parse_uuid(uuid).expect("uuid")),
                "mapping.txt",
                text.as_bytes().to_vec(),
            )
            .await
            .expect("store")
            .expect("a mapping");
        }

        let (events, _) = tracking
            .crud
            .list_error_events(group, project, Some(1), Some(10))
            .await
            .expect("events");
        let oldest = events.iter().map(|event| event.id).min().expect("events");
        let read = tracking
            .get_error_event(oldest, group, project)
            .await
            .expect("older crash");
        assert_eq!(
            read.exception_type, "CardRejected",
            "the event keeps its own"
        );
        let named = tracking
            .crud
            .get_error_group(group, project)
            .await
            .expect("group");
        assert_eq!(named.error_type, "PaymentFailed");
        assert_eq!(named.title, "PaymentFailed: Card declined");
    }
}

#[tokio::test]
async fn a_load_that_read_before_a_delete_does_not_bring_the_mapping_back() {
    let cache = ProguardCache::default();
    let key = (7, uuid::Uuid::new_v4());

    // A loader reads the row, then the mapping is deleted before it caches.
    let read_at = cache.generation();
    cache.forget(key.0, key.1).await;
    cache.cache_loaded(key, read_at, mapping()).await;
    assert!(
        cache.mappings.get(&key).await.is_none(),
        "the deleted mapping must not return to the cache"
    );

    // A load with nothing changed since its read is kept.
    let read_at = cache.generation();
    cache.cache_loaded(key, read_at, mapping()).await;
    assert!(cache.mappings.get(&key).await.is_some());
}

#[tokio::test]
async fn a_missing_mark_from_before_an_upload_is_dropped() {
    let cache = ProguardCache::default();
    let key = (7, uuid::Uuid::new_v4());
    let read_at = cache.generation();
    cache.changed();
    cache.cache_missing(key, read_at).await;
    assert!(!cache.missing.contains_key(&key));

    let read_at = cache.generation();
    cache.cache_missing(key, read_at).await;
    assert!(cache.missing.contains_key(&key));
}

#[tokio::test]
async fn an_upload_does_not_cache_a_mapping_deleted_after_it_committed() {
    let cache = ProguardCache::default();
    let key = (7, uuid::Uuid::new_v4());

    // The upload reads the generation, commits, and a delete removes the row
    // before the upload fills the cache: its own bump plus the delete's.
    let before_commit = cache.generation();
    cache.forget(key.0, key.1).await;
    cache.changed();
    cache.cache_stored(key, before_commit, 1, mapping()).await;
    assert!(
        cache.mappings.get(&key).await.is_none(),
        "a mapping deleted after its upload committed must not return to the cache"
    );

    // An upload that pruned one older mapping and raced with nothing keeps
    // its entry: those bumps are its own.
    let before_commit = cache.generation();
    cache.forget(key.0, uuid::Uuid::new_v4()).await;
    cache.changed();
    cache.cache_stored(key, before_commit, 2, mapping()).await;
    assert!(cache.mappings.get(&key).await.is_some());
}
