// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests of route filters, resolution and route CRUD; kept beside `routing.rs`
//! because inline they pushed it past 3,000 lines.

use super::*;
use sea_orm::ConnectionTrait;
use sea_orm_migration::MigratorTrait;
use temps_migrations::Migrator;
use temps_test_utils::TestDatabase;

macro_rules! routing_test_database_or_skip {
    () => {
        match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                let message = format!("{error:#}");
                if temps_test_utils::is_container_runtime_unavailable(&message)
                    || message.contains("Docker Desktop is unable to start")
                {
                    eprintln!("Skipping Docker-dependent routing test: {message}");
                    return;
                }
                panic!("Failed to create routing test database: {message}");
            }
        }
    };
}

#[test]
fn severity_range_is_inclusive() {
    let minimum = NotificationSeverity::Warning;
    let maximum = NotificationSeverity::Error;
    assert!(NotificationSeverity::Warning >= minimum);
    assert!(NotificationSeverity::Error <= maximum);
    assert!(NotificationSeverity::Info < minimum);
    assert!(NotificationSeverity::Critical > maximum);
}

#[test]
fn catch_all_route_names_are_stable_and_provider_specific() {
    assert_eq!(
        NotificationRoutingService::catch_all_route_name(42, "Slack alerts"),
        "All notifications - Slack alerts (provider 42)"
    );
    assert_ne!(
        NotificationRoutingService::catch_all_route_name(42, "Slack alerts"),
        NotificationRoutingService::catch_all_route_name(43, "Slack alerts")
    );
}

#[test]
fn catch_all_route_name_truncates_unusually_long_provider_names() {
    let long_name = "x".repeat(500);
    let name = NotificationRoutingService::catch_all_route_name(1, &long_name);
    assert!(
        name.chars().count() <= NotificationRoutingService::MAX_NAME_LENGTH,
        "generated catch-all route name must stay within the display bound: {} chars",
        name.chars().count()
    );
    assert!(name.starts_with("All notifications - "));
    assert!(name.ends_with("(provider 1)"));
}

#[test]
fn route_name_longer_than_the_limit_is_rejected() {
    let long_name = "x".repeat(NotificationRoutingService::MAX_NAME_LENGTH + 1);
    assert!(matches!(
        NotificationRoutingService::normalize_name(long_name),
        Err(NotificationRouteError::NameTooLong { .. })
    ));
}

#[test]
fn provider_ids_are_deduplicated_and_sorted() {
    let provider_ids = NotificationRoutingService::normalize_provider_ids(vec![3, 1, 3, 2])
        .expect("valid provider IDs should normalize");
    assert_eq!(provider_ids, vec![1, 2, 3]);
}

#[test]
fn route_requires_a_provider() {
    assert!(matches!(
        NotificationRoutingService::normalize_provider_ids(Vec::new()),
        Err(NotificationRouteError::NoProviders)
    ));
}

#[test]
fn severity_alias_is_stored_canonically() {
    assert_eq!(
        NotificationRoutingService::normalize_min_severity("warn".to_string())
            .expect("warn alias should be accepted"),
        "warning"
    );
}

#[test]
fn reversed_severity_range_is_rejected() {
    assert!(matches!(
        NotificationRoutingService::validate_severity_range("critical", "warning"),
        Err(NotificationRouteError::InvalidSeverityRange { .. })
    ));
}

#[tokio::test]
async fn route_crud_filters_severity_ranges_and_providers() {
    let test_db = routing_test_database_or_skip!();
    let now = Utc::now();
    let primary = notification_providers::ActiveModel {
        name: Set("Slack team alerts".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .expect("primary provider should insert");
    let disabled = notification_providers::ActiveModel {
        name: Set("Disabled Slack".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .expect("disabled provider should insert");
    let on_call = notification_providers::ActiveModel {
        name: Set("Slack on-call".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .expect("on-call provider should insert");
    let service = NotificationRoutingService::new(test_db.connection_arc());

    let missing_provider_error = service
        .create(CreateNotificationRoute {
            name: "Broken route".to_string(),
            enabled: true,
            min_severity: "warning".to_string(),
            max_severity: "error".to_string(),
            provider_ids: vec![i32::MAX],
            ..Default::default()
        })
        .await
        .expect_err("unknown provider must reject the route");
    assert!(matches!(
        missing_provider_error,
        NotificationRouteError::ProviderNotFound { .. }
    ));
    assert_eq!(
        service
            .list(1, 20)
            .await
            .expect("failed route creation must roll back")
            .total,
        0
    );

    let warning_route = service
        .create(CreateNotificationRoute {
            name: "Team alerts".to_string(),
            enabled: true,
            min_severity: "warning".to_string(),
            max_severity: "error".to_string(),
            provider_ids: vec![primary.id, disabled.id, primary.id],
            ..Default::default()
        })
        .await
        .expect("warning route should create");
    assert_eq!(warning_route.min_severity, "warning");
    assert_eq!(warning_route.max_severity, "error");
    assert_eq!(warning_route.provider_ids, vec![primary.id, disabled.id]);

    let critical_route = service
        .create(CreateNotificationRoute {
            name: "On-call".to_string(),
            enabled: true,
            min_severity: "critical".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![on_call.id],
            ..Default::default()
        })
        .await
        .expect("critical route should create");
    assert!(matches!(
        service
            .create(CreateNotificationRoute {
                name: "On-call".to_string(),
                enabled: true,
                min_severity: "error".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![primary.id],
                ..Default::default()
            })
            .await,
        Err(NotificationRouteError::DuplicateName { .. })
    ));

    assert!(service
        .resolve_provider_models(NotificationSeverity::Info, &RouteQuery::any())
        .await
        .expect("info routing should resolve")
        .is_empty());
    let warning = service
        .resolve_provider_models(NotificationSeverity::Warning, &RouteQuery::any())
        .await
        .expect("warning routing should resolve");
    assert_eq!(warning.len(), 1, "disabled providers must be excluded");
    assert_eq!(warning[0].id, primary.id);

    let critical = service
        .resolve_provider_models(NotificationSeverity::Critical, &RouteQuery::any())
        .await
        .expect("critical routing should resolve");
    assert_eq!(critical.len(), 1, "bounded ranges must not overlap");
    assert_eq!(critical[0].id, on_call.id);
    assert!(service
        .has_routable_provider()
        .await
        .expect("configured routing check should succeed"));

    let updated = service
        .update(
            warning_route.id,
            UpdateNotificationRoute {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("route should update");
    assert!(!updated.enabled);
    assert!(service
        .resolve_provider_models(NotificationSeverity::Warning, &RouteQuery::any())
        .await
        .expect("disabled route should resolve")
        .is_empty());

    service
        .delete(critical_route.id)
        .await
        .expect("route should delete");
    assert!(matches!(
        service.get(critical_route.id).await,
        Err(NotificationRouteError::RouteNotFound { .. })
    ));

    test_db
        .cleanup_all_tables()
        .await
        .expect("routing test data should clean up");
}

#[tokio::test]
async fn coverage_reports_matching_routes_and_enabled_providers() {
    let test_db = routing_test_database_or_skip!();
    let service = NotificationRoutingService::new(test_db.connection_arc());

    let empty = service
        .coverage(NotificationSeverity::Warning, &RouteQuery::any())
        .await
        .expect("coverage with no providers should resolve");
    assert!(empty.route_ids.is_empty());
    assert!(empty.provider_ids.is_empty());
    assert!(!empty.any_provider_configured);

    let now = Utc::now();
    let insert_provider = |name: &'static str, enabled: bool| notification_providers::ActiveModel {
        name: Set(name.to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(enabled),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let on_call = insert_provider("On-call channel", true)
        .insert(test_db.db.as_ref())
        .await
        .expect("on-call provider should insert");
    let muted = insert_provider("Muted channel", false)
        .insert(test_db.db.as_ref())
        .await
        .expect("muted provider should insert");
    let critical_route = service
        .create(CreateNotificationRoute {
            name: "Critical only".to_string(),
            enabled: true,
            min_severity: "critical".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![on_call.id],
            ..Default::default()
        })
        .await
        .expect("critical route should create");
    let warning_route = service
        .create(CreateNotificationRoute {
            name: "Warnings to muted".to_string(),
            enabled: true,
            min_severity: "warning".to_string(),
            max_severity: "error".to_string(),
            provider_ids: vec![muted.id],
            ..Default::default()
        })
        .await
        .expect("warning route should create");

    let warning = service
        .coverage(NotificationSeverity::Warning, &RouteQuery::any())
        .await
        .expect("warning coverage should resolve");
    assert_eq!(warning.route_ids, vec![warning_route.id]);
    assert!(
        warning.provider_ids.is_empty(),
        "a route whose only provider is disabled delivers nothing"
    );
    assert!(warning.any_provider_configured);

    let critical = service
        .coverage(NotificationSeverity::Critical, &RouteQuery::any())
        .await
        .expect("critical coverage should resolve");
    assert_eq!(critical.route_ids, vec![critical_route.id]);
    assert_eq!(critical.provider_ids, vec![on_call.id]);

    let (route, providers) = service
        .route_with_providers(warning_route.id)
        .await
        .expect("route providers should load");
    assert_eq!(route.id, warning_route.id);
    assert_eq!(
        providers.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![muted.id],
        "route tests must see disabled providers so they can be reported"
    );
    assert!(matches!(
        service.route_with_providers(i32::MAX).await,
        Err(NotificationRouteError::RouteNotFound { .. })
    ));

    test_db
        .cleanup_all_tables()
        .await
        .expect("coverage test data should clean up");
}

#[test]
fn coverage_severity_parsing_rejects_unknown_values() {
    assert_eq!(
        NotificationRoutingService::parse_severity(" Warn ").expect("alias should parse"),
        NotificationSeverity::Warning
    );
    assert!(matches!(
        NotificationRoutingService::parse_severity("loud"),
        Err(NotificationRouteError::InvalidSeverity { value }) if value == "loud"
    ));
}

#[tokio::test]
async fn migration_backfills_and_reverses_provider_specific_routes() {
    let mut test_db = routing_test_database_or_skip!();
    let migrations = Migrator::migrations();
    let migration_index = migrations
        .iter()
        .position(|migration| migration.name() == "m20260827_000001_create_notification_routes")
        .expect("notification routes migration must be registered");
    let migrations_to_remove = (migrations.len() - migration_index) as u32;

    Migrator::down(test_db.db.as_ref(), Some(migrations_to_remove))
        .await
        .expect("notification routes migration should roll down before legacy data is seeded");
    // The current entity also reads `use_for_account_email`, which a later
    // migration adds; give this mid-history schema that column so the model
    // can write and read it. The routes migration never touches it.
    sea_orm::ConnectionTrait::execute_unprepared(
        test_db.db.as_ref(),
        "ALTER TABLE notification_providers \
         ADD COLUMN IF NOT EXISTS use_for_account_email boolean NOT NULL DEFAULT false",
    )
    .await
    .expect("the account-email column should be added to the legacy schema");

    let now = Utc::now();
    let slack = notification_providers::ActiveModel {
        name: Set("Existing Slack".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("encrypted-slack-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .expect("legacy Slack provider should insert");
    let email = notification_providers::ActiveModel {
        name: Set("Existing email".to_string()),
        provider_type: Set("email".to_string()),
        config: Set("encrypted-email-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .expect("legacy email provider should insert");
    let disabled_webhook = notification_providers::ActiveModel {
        name: Set("Disabled webhook".to_string()),
        provider_type: Set("webhook".to_string()),
        config: Set("encrypted-webhook-config".to_string()),
        enabled: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .expect("disabled legacy webhook provider should insert");

    // Apply every later migration too, so the route columns the service reads exist
    Migrator::up(test_db.db.as_ref(), None)
        .await
        .expect("notification routes migration should apply to legacy providers");

    let routing = NotificationRoutingService::new(test_db.connection_arc());
    let routes = routing
        .list(1, 20)
        .await
        .expect("backfilled routes should be readable");
    assert_eq!(routes.total, 3);
    let provider_assignments: HashSet<Vec<i32>> = routes
        .items
        .iter()
        .map(|route| {
            assert!(route.enabled);
            assert_eq!(route.min_severity, "debug");
            assert_eq!(route.max_severity, "emergency");
            route.provider_ids.clone()
        })
        .collect();
    assert_eq!(
        provider_assignments,
        HashSet::from([vec![slack.id], vec![email.id], vec![disabled_webhook.id],])
    );
    let resolved = routing
        .resolve_provider_models(NotificationSeverity::Debug, &RouteQuery::any())
        .await
        .expect("backfilled routes should resolve enabled providers");
    assert_eq!(
        resolved
            .into_iter()
            .map(|provider| provider.id)
            .collect::<HashSet<_>>(),
        HashSet::from([slack.id, email.id]),
        "disabled providers keep their route for later re-enabling but do not receive alerts"
    );

    let mut disabled_webhook_active: notification_providers::ActiveModel =
        disabled_webhook.clone().into();
    disabled_webhook_active.enabled = Set(true);
    disabled_webhook_active
        .update(test_db.db.as_ref())
        .await
        .expect("legacy disabled provider should be enableable");
    let resolved_after_enabling = routing
        .resolve_provider_models(NotificationSeverity::Debug, &RouteQuery::any())
        .await
        .expect("backfilled route should activate when its provider is enabled");
    assert_eq!(
        resolved_after_enabling
            .into_iter()
            .map(|provider| provider.id)
            .collect::<HashSet<_>>(),
        HashSet::from([slack.id, email.id, disabled_webhook.id])
    );

    Migrator::down(test_db.db.as_ref(), Some(migrations_to_remove))
        .await
        .expect("notification routes migration should reverse cleanly");
    let down_error = notification_routes::Entity::find()
        .one(test_db.db.as_ref())
        .await
        .expect_err("notification_routes table must be removed by down migration");
    assert!(down_error.to_string().contains("notification_routes"));
    let join_down_error = notification_route_providers::Entity::find()
        .one(test_db.db.as_ref())
        .await
        .expect_err("notification_route_providers table must be removed by down migration");
    assert!(join_down_error
        .to_string()
        .contains("notification_route_providers"));
    // Counted by primary key alone: the rollback also removed columns the
    // current entity reads.
    let remaining: Vec<i32> = notification_providers::Entity::find()
        .select_only()
        .column(notification_providers::Column::Id)
        .into_tuple()
        .all(test_db.db.as_ref())
        .await
        .expect("legacy providers must remain after route migration rollback");
    assert_eq!(remaining.len(), 3);

    test_db.cleanup().await;
}

#[tokio::test]
async fn overlapping_routes_fan_out_and_deduplicate_providers() {
    let test_db = routing_test_database_or_skip!();
    let now = Utc::now();
    let general = notification_providers::ActiveModel {
        name: Set("Slack general".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .expect("general provider should insert");
    let incidents = notification_providers::ActiveModel {
        name: Set("Slack incidents".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .expect("incidents provider should insert");
    let service = NotificationRoutingService::new(test_db.connection_arc());

    // "Default route" matches everything and points at #general.
    service
        .create(CreateNotificationRoute {
            name: "Default route".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![general.id],
            ..Default::default()
        })
        .await
        .expect("default route should create");
    // "Critical incidents" overlaps Default's range for Critical/Emergency
    // and points at #incidents — both routes must fire, once each, for a
    // Critical event.
    service
        .create(CreateNotificationRoute {
            name: "Critical incidents".to_string(),
            enabled: true,
            min_severity: "critical".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![incidents.id, general.id],
            ..Default::default()
        })
        .await
        .expect("critical incidents route should create");

    let warning = service
        .resolve_provider_models(NotificationSeverity::Warning, &RouteQuery::any())
        .await
        .expect("warning routing should resolve");
    assert_eq!(
        warning.iter().map(|p| p.id).collect::<HashSet<_>>(),
        HashSet::from([general.id]),
        "only the non-overlapping Default route matches a Warning event"
    );

    let critical = service
        .resolve_provider_models(NotificationSeverity::Critical, &RouteQuery::any())
        .await
        .expect("critical routing should resolve");
    let critical_ids: Vec<i32> = critical.iter().map(|p| p.id).collect();
    assert_eq!(
        critical_ids.len(),
        2,
        "a Critical event matched by both overlapping routes must still \
         deliver once per distinct provider, not once per matching route: {critical_ids:?}"
    );
    assert_eq!(
        critical.into_iter().map(|p| p.id).collect::<HashSet<_>>(),
        HashSet::from([general.id, incidents.id]),
        "fan-out must include every provider from every matching route, deduplicated"
    );

    test_db
        .cleanup_all_tables()
        .await
        .expect("overlapping route test data should clean up");
}

fn row(project_id: i32, environment_id: Option<i32>) -> NotificationRouteProject {
    NotificationRouteProject {
        project_id,
        environment_id,
    }
}

fn notification_in(
    project_id: Option<i32>,
    environment_id: Option<i32>,
    source: Option<NotificationSource>,
) -> RouteQuery {
    let mut notification = Notification::new("t", "m");
    notification.project_id = project_id;
    notification.environment_id = environment_id;
    notification.source = source;
    RouteQuery::for_notification(&notification)
}

#[test]
fn a_route_without_filters_matches_every_notification() {
    for query in [
        notification_in(None, None, None),
        notification_in(Some(1), Some(2), Some(NotificationSource::Uptime)),
        RouteQuery::any(),
    ] {
        assert!(query.matches_sources(None));
        assert!(query.matches_projects(false, &[]));
    }
}

#[test]
fn a_project_filter_matches_its_projects_and_environments() {
    let rows = [row(1, None), row(2, Some(20))];
    assert!(notification_in(Some(1), Some(10), None).matches_projects(true, &rows));
    assert!(notification_in(Some(1), None, None).matches_projects(true, &rows));
    assert!(notification_in(Some(2), Some(20), None).matches_projects(true, &rows));
    assert!(
        !notification_in(Some(2), Some(21), None).matches_projects(true, &rows),
        "another environment of a project narrowed to one is not forwarded"
    );
    assert!(
        !notification_in(Some(2), None, None).matches_projects(true, &rows),
        "a project-wide notification is not forwarded by an environment row"
    );
    assert!(!notification_in(Some(3), None, None).matches_projects(true, &rows));
    assert!(
        !notification_in(None, None, None).matches_projects(true, &rows),
        "a notification without a project skips project-filtered routes"
    );
}

#[test]
fn a_notification_known_to_have_no_environment_skips_environment_rows() {
    let environment_rows = [row(2, Some(20))];
    let whole_project = [row(2, None)];
    let known = RouteQuery::partial(Some(2), None, Some(NotificationSource::MetricAlert));
    assert!(
        known.matches_projects(true, &environment_rows),
        "an unknown environment may be the one the route forwards"
    );
    assert!(!known
        .without_environment()
        .matches_projects(true, &environment_rows));
    assert!(known
        .without_environment()
        .matches_projects(true, &whole_project));
    let any_project = RouteQuery::any().without_environment();
    assert!(!any_project.matches_projects(true, &environment_rows));
    assert!(any_project.matches_projects(true, &whole_project));
}

#[test]
fn a_route_whose_projects_were_all_deleted_matches_nothing() {
    for query in [
        notification_in(Some(1), Some(10), Some(NotificationSource::Uptime)),
        notification_in(None, None, None),
        RouteQuery::any(),
    ] {
        assert!(!query.matches_projects(true, &[]));
    }
}

#[test]
fn a_source_filter_matches_only_its_sources() {
    let sources = vec!["uptime".to_string(), "cron_monitor".to_string()];
    assert!(
        notification_in(None, None, Some(NotificationSource::Uptime))
            .matches_sources(Some(&sources))
    );
    assert!(
        !notification_in(None, None, Some(NotificationSource::ErrorTracking))
            .matches_sources(Some(&sources))
    );
    assert!(
        !notification_in(None, None, None).matches_sources(Some(&sources)),
        "a notification without a source skips source-filtered routes"
    );
}

/// A source this binary does not know (stored by a newer one) is never
/// sent, so coverage must not report a route filtered only on such
/// sources as covering anything: delivery would skip it.
#[test]
fn coverage_and_delivery_agree_on_a_filter_of_unknown_sources() {
    let unknown = vec!["future_kind".to_string()];
    assert!(!RouteQuery::any().matches_sources(Some(&unknown)));
    assert!(!RouteQuery::partial(Some(1), None, None).matches_sources(Some(&unknown)));
    for source in NotificationSource::ALL {
        assert!(!notification_in(None, None, Some(source)).matches_sources(Some(&unknown)));
    }
    let mixed = vec!["future_kind".to_string(), "uptime".to_string()];
    assert!(RouteQuery::any().matches_sources(Some(&mixed)));
}

#[test]
fn a_partial_query_treats_an_unknown_environment_or_source_as_any() {
    let rows = [row(1, Some(10))];
    let sources = vec!["uptime".to_string()];
    assert!(RouteQuery::partial(None, None, None).matches_sources(Some(&sources)));
    assert!(RouteQuery::partial(Some(1), None, None).matches_projects(true, &rows));
    assert!(!RouteQuery::partial(Some(2), None, None).matches_projects(true, &rows));
    assert!(!RouteQuery::partial(Some(1), Some(11), None).matches_projects(true, &rows));
    assert!(
        !RouteQuery::partial(None, None, Some(NotificationSource::Platform))
            .matches_sources(Some(&sources))
    );
}

/// Coverage asked without a project is about a notification that carries
/// none (an alarm of a database linked to no project), so it must agree with
/// delivery: only a route without a project filter covers it.
#[test]
fn coverage_and_delivery_agree_on_a_notification_without_a_project() {
    let rows = [row(1, None)];
    let source = Some(NotificationSource::MetricAlert);
    for query in [
        RouteQuery::partial(None, None, source),
        RouteQuery::partial(None, None, source).without_environment(),
        notification_in(None, None, source),
    ] {
        assert!(!query.matches_projects(true, &rows), "{query:?}");
        assert!(!query.matches_projects(true, &[]), "{query:?}");
        assert!(query.matches_projects(false, &[]), "{query:?}");
    }
}

/// A member of project 1 only: a route shared with project 2 delivers
/// project 1's notifications, so it covers them; project 2's rows never
/// match, whatever is asked.
#[test]
fn a_route_shared_with_a_hidden_project_covers_the_visible_one() {
    let member = RouteVisibility::Only(HashSet::from([1]));
    let shared = || vec![row(1, None), row(2, None)];
    let own = RouteQuery::partial(Some(1), None, None);
    let other = RouteQuery::partial(Some(2), None, None);
    assert!(own.matches_visible_projects(true, shared(), &member));
    assert!(!own.matches_visible_projects(true, vec![row(2, None)], &member));
    assert!(!other.matches_visible_projects(true, shared(), &member));
    assert!(!RouteQuery::any().matches_visible_projects(true, vec![row(2, None)], &member));
    assert!(other.matches_visible_projects(true, shared(), &RouteVisibility::All));
    assert!(own.matches_visible_projects(false, vec![], &member));

    // The visible project's own environment still decides.
    let narrowed = vec![row(1, Some(10)), row(2, None)];
    assert!(!own
        .without_environment()
        .matches_visible_projects(true, narrowed, &member));
}

#[test]
fn sources_are_parsed_deduplicated_and_empty_means_every_source() {
    assert_eq!(
        NotificationRoutingService::normalize_sources(vec![
            "platform".to_string(),
            " Uptime ".to_string(),
            "uptime".to_string(),
        ])
        .expect("known sources should parse"),
        Some(vec!["uptime".to_string(), "platform".to_string()])
    );
    assert_eq!(
        NotificationRoutingService::normalize_sources(Vec::new()).expect("empty is valid"),
        None
    );
    assert!(matches!(
        NotificationRoutingService::normalize_sources(vec!["backup".to_string()]),
        Err(NotificationRouteError::InvalidSource { value }) if value == "backup"
    ));
}

#[test]
fn project_rows_drop_environments_of_projects_forwarded_whole() {
    assert_eq!(
        NotificationRoutingService::normalize_projects(vec![
            row(2, Some(20)),
            row(1, Some(10)),
            row(1, None),
            row(2, Some(20)),
        ])
        .expect("rows should normalize"),
        NormalizedProjects {
            kept: vec![row(1, None), row(2, Some(20))],
            redundant: vec![row(1, Some(10))],
        }
    );
    let too_many = (0..=NotificationRoutingService::MAX_PROJECTS as i32)
        .map(|project_id| row(project_id, None))
        .collect();
    assert!(matches!(
        NotificationRoutingService::normalize_projects(too_many),
        Err(NotificationRouteError::TooManyProjects { .. })
    ));
}

pub(crate) async fn insert_project(db: &DatabaseConnection, slug: &str) -> (i32, i32) {
    use temps_entities::{preset::Preset, upstream_config::UpstreamList};
    let now = Utc::now();
    let project = projects::ActiveModel {
        name: Set(slug.to_string()),
        slug: Set(slug.to_string()),
        repo_owner: Set("owner".to_string()),
        repo_name: Set(slug.to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::NextJs),
        directory: Set("/".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        is_deleted: Set(false),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("project should insert");
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("production".to_string()),
        slug: Set(format!("{slug}-production")),
        host: Set(format!("{slug}.example.com")),
        subdomain: Set(format!("{slug}.example.com")),
        upstreams: Set(UpstreamList::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("environment should insert");
    (project.id, environment.id)
}

async fn provider_ids_for(
    service: &NotificationRoutingService,
    severity: NotificationSeverity,
    query: RouteQuery,
) -> HashSet<i32> {
    service
        .resolve_provider_models(severity, &query)
        .await
        .expect("routing should resolve")
        .into_iter()
        .map(|provider| provider.id)
        .collect()
}

#[tokio::test]
async fn routes_filtered_by_project_and_source_reach_only_their_channels() {
    let test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let insert_provider = |name: &'static str| notification_providers::ActiveModel {
        name: Set(name.to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let status = insert_provider("status channel")
        .insert(db)
        .await
        .expect("provider");
    let alerts = insert_provider("alerts channel")
        .insert(db)
        .await
        .expect("provider");
    let infra = insert_provider("infra channel")
        .insert(db)
        .await
        .expect("provider");
    let (shop, shop_production) = insert_project(db, "shop").await;
    let (blog, blog_production) = insert_project(db, "blog").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());

    let status_route = service
        .create(CreateNotificationRoute {
            name: "Shop uptime, production".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![status.id],
            projects: vec![row(shop, Some(shop_production))],
            sources: vec!["uptime".to_string()],
        })
        .await
        .expect("project and source route should create");
    assert!(status_route.project_filter);
    assert_eq!(
        status_route.projects,
        vec![row(shop, Some(shop_production))]
    );
    assert_eq!(status_route.sources, vec![NotificationSource::Uptime]);
    service
        .create(CreateNotificationRoute {
            name: "Blog cron and errors".to_string(),
            enabled: true,
            min_severity: "warning".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![alerts.id],
            projects: vec![row(blog, None)],
            sources: vec!["cron_monitor".to_string(), "error_tracking".to_string()],
        })
        .await
        .expect("project route should create");
    service
        .create(CreateNotificationRoute {
            name: "Platform".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![infra.id],
            sources: vec!["platform".to_string()],
            ..Default::default()
        })
        .await
        .expect("source-only route should create");

    let warning = NotificationSeverity::Warning;
    let uptime = Some(NotificationSource::Uptime);
    assert_eq!(
        provider_ids_for(
            &service,
            warning,
            notification_in(Some(shop), Some(shop_production), uptime)
        )
        .await,
        HashSet::from([status.id])
    );
    assert!(
        provider_ids_for(
            &service,
            warning,
            notification_in(Some(blog), Some(blog_production), uptime)
        )
        .await
        .is_empty(),
        "uptime of a project no route forwards reaches nobody"
    );
    assert_eq!(
        provider_ids_for(
            &service,
            warning,
            notification_in(
                Some(blog),
                Some(blog_production),
                Some(NotificationSource::ErrorTracking)
            )
        )
        .await,
        HashSet::from([alerts.id])
    );
    assert!(
        provider_ids_for(
            &service,
            NotificationSeverity::Info,
            notification_in(Some(blog), None, Some(NotificationSource::CronMonitor))
        )
        .await
        .is_empty(),
        "the severity range still applies to a filtered route"
    );
    assert_eq!(
        provider_ids_for(
            &service,
            warning,
            notification_in(None, None, Some(NotificationSource::Platform))
        )
        .await,
        HashSet::from([infra.id]),
        "a notification without a project reaches only routes without a project filter"
    );
    assert!(
        provider_ids_for(&service, warning, notification_in(Some(shop), None, None))
            .await
            .is_empty(),
        "a notification without a source skips source-filtered routes"
    );

    let coverage = service
        .coverage(warning, &RouteQuery::partial(Some(shop), None, uptime))
        .await
        .expect("coverage should resolve");
    assert_eq!(coverage.route_ids, vec![status_route.id]);
    assert_eq!(coverage.provider_ids, vec![status.id]);

    assert!(matches!(
        service
            .create(CreateNotificationRoute {
                name: "Unknown source".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![status.id],
                sources: vec!["backup".to_string()],
                ..Default::default()
            })
            .await,
        Err(NotificationRouteError::InvalidSource { .. })
    ));
    assert!(matches!(
        service
            .create(CreateNotificationRoute {
                name: "Missing project".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![status.id],
                projects: vec![row(i32::MAX, None)],
                ..Default::default()
            })
            .await,
        Err(NotificationRouteError::ProjectNotFound { project_id }) if project_id == i32::MAX
    ));
    assert!(matches!(
        service
            .create(CreateNotificationRoute {
                name: "Environment of another project".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![status.id],
                projects: vec![row(shop, Some(blog_production))],
                ..Default::default()
            })
            .await,
        Err(NotificationRouteError::EnvironmentNotFound { project_id, environment_id })
            if project_id == shop && environment_id == blog_production
    ));
    // A whole-project row makes its environment rows redundant, but a foreign one is still refused.
    assert!(matches!(
        service
            .create(CreateNotificationRoute {
                name: "Whole project with a foreign environment".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![status.id],
                projects: vec![row(shop, None), row(shop, Some(blog_production))],
                ..Default::default()
            })
            .await,
        Err(NotificationRouteError::EnvironmentNotFound { project_id, environment_id })
            if project_id == shop && environment_id == blog_production
    ));
    assert!(matches!(
        service
            .update(
                status_route.id,
                UpdateNotificationRoute {
                    projects: Some(vec![row(shop, None), row(shop, Some(i32::MAX))]),
                    ..Default::default()
                },
            )
            .await,
        Err(NotificationRouteError::EnvironmentNotFound { project_id, environment_id })
            if project_id == shop && environment_id == i32::MAX
    ));
    let whole = service
        .create(CreateNotificationRoute {
            name: "Whole shop".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![status.id],
            projects: vec![row(shop, None), row(shop, Some(shop_production))],
            ..Default::default()
        })
        .await
        .expect("an own redundant environment row should be accepted");
    assert_eq!(whole.projects, vec![row(shop, None)]);
    service
        .delete(whole.id)
        .await
        .expect("the whole-project route should delete");

    // Clearing both filters makes the route forward everything again.
    let cleared = service
        .update(
            status_route.id,
            UpdateNotificationRoute {
                projects: Some(Vec::new()),
                sources: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await
        .expect("filters should clear");
    assert!(!cleared.project_filter);
    assert!(cleared.projects.is_empty());
    assert!(cleared.sources.is_empty());
    assert!(
        provider_ids_for(&service, warning, notification_in(None, None, None))
            .await
            .contains(&status.id)
    );

    test_db
        .cleanup_all_tables()
        .await
        .expect("filter test data should clean up");
}

/// A save that leaves `enabled` out still writes it, from the route it
/// read: that read must wait for a concurrent save, or a rename committed
/// after another operator's disable turns delivery back on.
#[tokio::test]
async fn a_rename_saved_during_a_disable_keeps_the_route_disabled() {
    let mut test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let provider = notification_providers::ActiveModel {
        name: Set("operations webhook".to_string()),
        provider_type: Set("webhook".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("provider");
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = service
        .create(CreateNotificationRoute {
            name: "Operations".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![provider.id],
            ..Default::default()
        })
        .await
        .expect("route should create");

    // Another operator's disable holds the row, not yet committed.
    let disable = db.begin().await.expect("begin the disable");
    disable
        .execute_unprepared(&format!(
            "UPDATE notification_routes SET enabled = FALSE, filtered_enabled = FALSE \
             WHERE id = {}",
            route.id
        ))
        .await
        .expect("disable the route");
    let renamer = service.clone();
    let rename = tokio::spawn(async move {
        renamer
            .update(
                route.id,
                UpdateNotificationRoute {
                    name: Some("Operations team".to_string()),
                    ..Default::default()
                },
            )
            .await
    });
    // Let the rename read the route and reach the row lock.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    disable.commit().await.expect("commit the disable");

    let renamed = rename
        .await
        .expect("rename task")
        .expect("rename should save");
    assert_eq!(renamed.name, "Operations team");
    assert!(
        !renamed.enabled,
        "the rename must not re-enable the route disabled while it waited"
    );
    let stored = service.get(route.id).await.expect("route loads");
    assert!(!stored.enabled, "{stored:?}");

    test_db.cleanup().await;
}

/// A save is authorized against the projects the route forwarded when the
/// handler read it. When an administrator moves the route to another project
/// before the save takes its lock, the save (and a delete) must be refused,
/// never replace the destinations of a project the caller was not checked for.
#[tokio::test]
async fn a_save_authorized_for_projects_the_route_no_longer_forwards_is_refused() {
    let mut test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let insert_provider = |name: &'static str| notification_providers::ActiveModel {
        name: Set(name.to_string()),
        provider_type: Set("webhook".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let admin_hook = insert_provider("admin hook")
        .insert(db)
        .await
        .expect("provider");
    let member_hook = insert_provider("member hook")
        .insert(db)
        .await
        .expect("provider");
    let (checked_project, _) = insert_project(db, "checked-project").await;
    let (moved_to_project, _) = insert_project(db, "moved-to-project").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = service
        .create(CreateNotificationRoute {
            name: "Moved route".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![admin_hook.id],
            projects: vec![row(checked_project, None)],
            ..Default::default()
        })
        .await
        .expect("route should create");

    // The caller was checked for `checked_project`; the route then moves.
    service
        .update(
            route.id,
            UpdateNotificationRoute {
                projects: Some(vec![row(moved_to_project, None)]),
                ..Default::default()
            },
        )
        .await
        .expect("the administrator's move saves");

    let redirect = UpdateNotificationRoute {
        provider_ids: Some(vec![member_hook.id]),
        ..Default::default()
    };
    let refused = service
        .update_authorized(
            route.id,
            redirect.clone(),
            &AuthorizedRouteProjects::new(true, vec![checked_project]),
        )
        .await;
    assert!(
        matches!(refused, Err(NotificationRouteError::ProjectsChanged { route_id }) if route_id == route.id),
        "{refused:?}"
    );
    let refused = service
        .delete_authorized(
            route.id,
            &AuthorizedRouteProjects::new(true, vec![checked_project]),
        )
        .await;
    assert!(
        matches!(refused, Err(NotificationRouteError::ProjectsChanged { route_id }) if route_id == route.id),
        "{refused:?}"
    );
    let stored = service.get(route.id).await.expect("the route survives");
    assert_eq!(stored.provider_ids, vec![admin_hook.id]);
    assert_eq!(stored.projects, vec![row(moved_to_project, None)]);

    // Checked for what it forwards now, both go through.
    let saved = service
        .update_authorized(
            route.id,
            redirect,
            &AuthorizedRouteProjects::new(true, vec![moved_to_project]),
        )
        .await
        .expect("a save checked for the current projects goes through");
    assert_eq!(saved.provider_ids, vec![member_hook.id]);
    service
        .delete_authorized(
            route.id,
            &AuthorizedRouteProjects::new(true, vec![moved_to_project]),
        )
        .await
        .expect("a delete checked for the current projects goes through");

    test_db.cleanup().await;
}

/// A route read shows only the projects the caller may see: a route that
/// forwards none of them is left out of the list and the count, and one that
/// forwards some of them shows only those, marked as having hidden ones.
#[tokio::test]
async fn route_reads_hide_projects_the_caller_cannot_see() {
    let mut test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let provider = notification_providers::ActiveModel {
        name: Set("hook".to_string()),
        provider_type: Set("webhook".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("provider");
    let (own, _) = insert_project(db, "visible-project").await;
    let (other, other_environment) = insert_project(db, "hidden-project").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let create = |name: &'static str, projects: Vec<NotificationRouteProject>| {
        let service = service.clone();
        async move {
            service
                .create(CreateNotificationRoute {
                    name: name.to_string(),
                    enabled: true,
                    min_severity: "debug".to_string(),
                    max_severity: "emergency".to_string(),
                    provider_ids: vec![provider.id],
                    projects,
                    ..Default::default()
                })
                .await
                .expect("route should create")
        }
    };
    let everything = create("a every project", vec![]).await;
    let mixed = create(
        "b mixed",
        vec![row(own, None), row(other, Some(other_environment))],
    )
    .await;
    let hidden = create("c hidden", vec![row(other, Some(other_environment))]).await;
    let mine = create("d mine", vec![row(own, None)]).await;

    let visibility = RouteVisibility::Only([own].into_iter().collect());
    let page = service
        .list_visible(1, 20, &visibility)
        .await
        .expect("routes list");
    assert_eq!(page.total, 3);
    let ids: Vec<i32> = page.items.iter().map(|route| route.id).collect();
    assert_eq!(ids, vec![everything.id, mixed.id, mine.id]);
    let shown_mixed = &page.items[1];
    assert_eq!(shown_mixed.projects, vec![row(own, None)]);
    assert!(shown_mixed.has_hidden_projects);
    // Every project, the hidden one included: this caller cannot save it.
    assert!(page.items[0].has_hidden_projects);
    assert!(!page.items[2].has_hidden_projects);
    let unconfined = service.list(1, 20).await.expect("routes list");
    assert!(
        unconfined
            .items
            .iter()
            .all(|route| !route.has_hidden_projects),
        "nothing is hidden from a caller who may see every project"
    );

    let detail = service
        .get_visible(mixed.id, &visibility)
        .await
        .expect("the mixed route shows");
    assert_eq!(detail.projects, vec![row(own, None)]);
    assert!(detail.has_hidden_projects);
    let refused = service.get_visible(hidden.id, &visibility).await;
    assert!(
        matches!(refused, Err(NotificationRouteError::RouteNotFound { route_id }) if route_id == hidden.id),
        "{refused:?}"
    );

    // Naming the hidden projects selects the same routes as the visible ones.
    let page = service
        .read_page(1, 20, &RouteListFilter::Hiding(vec![other]))
        .await
        .expect("routes list");
    assert_eq!(page.project_ids(), vec![own.min(other), own.max(other)]);
    let page = page.show(&visibility);
    assert_eq!(page.total, 3);
    let ids: Vec<i32> = page.items.iter().map(|route| route.id).collect();
    assert_eq!(ids, vec![everything.id, mixed.id, mine.id]);
    let page = service
        .read_page(1, 20, &RouteListFilter::Hiding(Vec::new()))
        .await
        .expect("routes list");
    assert_eq!(page.show(&RouteVisibility::All).total, 4);

    // Seeing no project at all still shows the routes no project limits.
    let page = service
        .list_visible(1, 20, &RouteVisibility::Only(HashSet::new()))
        .await
        .expect("routes list");
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].id, everything.id);

    // Every project: everything, unchanged.
    let page = service
        .list_visible(1, 20, &RouteVisibility::All)
        .await
        .expect("routes list");
    assert_eq!(page.total, 4);
    assert!(page.items.iter().all(|route| !route.has_hidden_projects));
    // Referenced projects come in id order, in batches.
    let (first, second) = (own.min(other), own.max(other));
    for (after, limit, expected) in [
        (None, 10, vec![first, second]),
        (None, 1, vec![first]),
        (Some(first), 1, vec![second]),
        (Some(second), 1, vec![]),
    ] {
        let referenced = service
            .referenced_project_ids_after(after, limit)
            .await
            .expect("projects list");
        assert_eq!(referenced, expected, "after {after:?}, limit {limit}");
    }

    test_db.cleanup().await;
}

/// A route whose only row a caller can see is an environment deleted since
/// still names that caller's project, and forwards it again once the
/// environment is restored: it is counted and listed alike, with no row to
/// show and the mark that it holds projects the caller cannot change. A
/// caller with access to none of its stored projects finds neither.
#[tokio::test]
async fn a_route_whose_visible_environment_was_deleted_is_counted_and_listed_alike() {
    let mut test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let provider = notification_providers::ActiveModel {
        name: Set("hook".to_string()),
        provider_type: Set("webhook".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("provider");
    let (own, own_environment) = insert_project(db, "deleted-env-own").await;
    let (other, _) = insert_project(db, "deleted-env-other").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = service
        .create(CreateNotificationRoute {
            name: "Own environment and other project".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![provider.id],
            projects: vec![row(own, Some(own_environment)), row(other, None)],
            ..Default::default()
        })
        .await
        .expect("route should create");
    db.execute_unprepared(&format!(
        "UPDATE environments SET deleted_at = NOW() WHERE id = {own_environment}"
    ))
    .await
    .expect("delete the environment");

    let visibility = RouteVisibility::Only([own].into_iter().collect());
    let page = service
        .list_visible(1, 20, &visibility)
        .await
        .expect("routes list");
    assert_eq!(page.total, 1, "{page:?}");
    assert_eq!(page.items.len(), 1, "{page:?}");
    assert!(page.items[0].projects.is_empty(), "{page:?}");
    assert!(page.items[0].has_hidden_projects, "{page:?}");
    let detail = service
        .get_visible(route.id, &visibility)
        .await
        .expect("the route names a project the caller can access");
    assert!(detail.projects.is_empty(), "{detail:?}");
    assert!(detail.has_hidden_projects, "{detail:?}");

    let (unrelated, _) = insert_project(db, "deleted-env-unrelated").await;
    let visibility = RouteVisibility::Only([unrelated].into_iter().collect());
    let page = service
        .list_visible(1, 20, &visibility)
        .await
        .expect("routes list");
    assert_eq!(page.total, 0, "{page:?}");
    assert!(page.items.is_empty(), "{page:?}");
    let detail = service.get_visible(route.id, &visibility).await;
    assert!(
        matches!(detail, Err(NotificationRouteError::RouteNotFound { route_id }) if route_id == route.id),
        "{detail:?}"
    );

    test_db.cleanup().await;
}

#[tokio::test]
async fn a_route_update_during_resolution_is_seen_whole_or_not_at_all() {
    let test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let insert_provider = |name: &'static str| notification_providers::ActiveModel {
        name: Set(name.to_string()),
        provider_type: Set("webhook".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let operations = insert_provider("operations webhook")
        .insert(db)
        .await
        .expect("provider");
    let project_b_hook = insert_provider("project B webhook")
        .insert(db)
        .await
        .expect("provider");
    let (project_a, _) = insert_project(db, "project-a").await;
    let (project_b, _) = insert_project(db, "project-b").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = service
        .create(CreateNotificationRoute {
            name: "Everything to operations".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![operations.id],
            ..Default::default()
        })
        .await
        .expect("route should create");

    // While a project A alert is being resolved, an admin narrows the
    // route to project B and points it at B's webhook in one save.
    let editor = service.clone();
    let (_, providers) = service
        .routed_providers_between(
            Some(NotificationSeverity::Critical),
            &notification_in(Some(project_a), None, None),
            &RouteVisibility::All,
            || async move {
                editor
                    .update(
                        route.id,
                        UpdateNotificationRoute {
                            provider_ids: Some(vec![project_b_hook.id]),
                            projects: Some(vec![row(project_b, None)]),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("route should update");
            },
        )
        .await
        .expect("routing should resolve");
    let reached: Vec<i32> = providers.iter().map(|provider| provider.id).collect();
    assert_eq!(
        reached,
        vec![operations.id],
        "project A's alert follows the route as it was when resolution began, \
         never the old filter with the new destinations"
    );
    assert!(
        provider_ids_for(
            &service,
            NotificationSeverity::Critical,
            notification_in(Some(project_a), None, None)
        )
        .await
        .is_empty(),
        "after the update, project A's alerts reach nobody"
    );

    test_db
        .cleanup_all_tables()
        .await
        .expect("snapshot test data should clean up");
}

#[tokio::test]
async fn a_route_whose_projects_are_deleted_stops_forwarding_instead_of_widening() {
    let test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let provider = notification_providers::ActiveModel {
        name: Set("project channel".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("provider should insert");
    let (project_id, environment_id) = insert_project(db, "gone").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = service
        .create(CreateNotificationRoute {
            name: "Gone project".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![provider.id],
            projects: vec![row(project_id, Some(environment_id))],
            ..Default::default()
        })
        .await
        .expect("route should create");

    projects::Entity::delete_by_id(project_id)
        .exec(db)
        .await
        .expect("project should delete");

    let reloaded = service.get(route.id).await.expect("route should remain");
    assert!(
        reloaded.projects.is_empty(),
        "rows cascade with the project"
    );
    assert!(reloaded.project_filter, "the route stays narrowed");
    for query in [
        notification_in(None, None, None),
        notification_in(Some(project_id), Some(environment_id), None),
        RouteQuery::any(),
    ] {
        assert!(
            provider_ids_for(&service, NotificationSeverity::Critical, query)
                .await
                .is_empty(),
            "a route whose projects are gone must not widen to every project"
        );
    }

    test_db
        .cleanup_all_tables()
        .await
        .expect("deleted project test data should clean up");
}

#[tokio::test]
async fn a_combined_notification_reaches_each_destination_of_its_sources_once() {
    let test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let insert_provider = |name: &'static str| notification_providers::ActiveModel {
        name: Set(name.to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let shared = insert_provider("shared channel")
        .insert(db)
        .await
        .expect("provider");
    let deploys = insert_provider("deploy channel")
        .insert(db)
        .await
        .expect("provider");
    let metrics = insert_provider("metrics channel")
        .insert(db)
        .await
        .expect("provider");
    let service = NotificationRoutingService::new(test_db.connection_arc());
    for (name, provider_id, sources) in [
        (
            "Shared, both kinds",
            shared.id,
            vec!["deployment", "metric_alert"],
        ),
        ("Shared, everything", shared.id, vec![]),
        ("Deployments", deploys.id, vec!["deployment"]),
        ("Metric alerts", metrics.id, vec!["metric_alert"]),
    ] {
        service
            .create(CreateNotificationRoute {
                name: name.to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![provider_id],
                sources: sources.into_iter().map(str::to_string).collect(),
                ..Default::default()
            })
            .await
            .expect("route should create");
    }

    for (primary, extra) in [
        (
            NotificationSource::Deployment,
            NotificationSource::MetricAlert,
        ),
        (
            NotificationSource::MetricAlert,
            NotificationSource::Deployment,
        ),
    ] {
        let mut recovery = Notification::new("Resolved: 2 alarms", "Both cleared");
        recovery.source = Some(primary);
        recovery.extra_sources = vec![extra];
        let reached: Vec<i32> = service
            .resolve_provider_models(
                NotificationSeverity::Info,
                &RouteQuery::for_notification(&recovery),
            )
            .await
            .expect("routing should resolve")
            .into_iter()
            .map(|provider| provider.id)
            .collect();
        let mut sorted = reached.clone();
        sorted.sort_unstable();
        let mut expected = vec![shared.id, deploys.id, metrics.id];
        expected.sort_unstable();
        assert_eq!(
            sorted, expected,
            "{primary}+{extra}: each destination once, including the one per source"
        );
    }

    let mut lifecycle_only = Notification::new("Resolved: restart", "Cleared");
    lifecycle_only.source = Some(NotificationSource::Deployment);
    assert_eq!(
        provider_ids_for(
            &service,
            NotificationSeverity::Info,
            RouteQuery::for_notification(&lifecycle_only)
        )
        .await,
        HashSet::from([shared.id, deploys.id]),
        "a single-source notification still skips the other source's destination"
    );

    test_db
        .cleanup_all_tables()
        .await
        .expect("combined notification test data should clean up");
}

#[tokio::test]
async fn soft_deleted_environments_and_projects_leave_the_route_editable() {
    let test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let provider = notification_providers::ActiveModel {
        name: Set("project channel".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("provider should insert");
    let (shop, shop_production) = insert_project(db, "shop").await;
    let (blog, blog_production) = insert_project(db, "blog").await;
    let (gone, _) = insert_project(db, "gone").await;
    let staging = environments::ActiveModel {
        project_id: Set(shop),
        name: Set("staging".to_string()),
        slug: Set("shop-staging".to_string()),
        host: Set("shop-staging.example.com".to_string()),
        subdomain: Set("shop-staging.example.com".to_string()),
        upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("environment should insert");
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = service
        .create(CreateNotificationRoute {
            name: "Shop and blog".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![provider.id],
            projects: vec![
                row(shop, Some(shop_production)),
                row(shop, Some(staging.id)),
                row(blog, Some(blog_production)),
                row(gone, None),
            ],
            ..Default::default()
        })
        .await
        .expect("route should create");

    let mut retired: environments::ActiveModel = staging.into();
    retired.deleted_at = Set(Some(now));
    retired
        .update(db)
        .await
        .expect("environment should soft-delete");
    let mut deleted: projects::ActiveModel = projects::Entity::find_by_id(gone)
        .one(db)
        .await
        .expect("project should load")
        .expect("project should exist")
        .into();
    deleted.is_deleted = Set(true);
    deleted
        .update(db)
        .await
        .expect("project should soft-delete");

    let reloaded = service.get(route.id).await.expect("route should load");
    assert_eq!(
        reloaded.projects,
        vec![
            row(shop, Some(shop_production)),
            row(blog, Some(blog_production))
        ],
        "rows of a soft-deleted environment or project are not shown"
    );
    let listed = service
        .list(1, 20)
        .await
        .expect("routes should list")
        .items
        .into_iter()
        .find(|listed| listed.id == route.id)
        .expect("the route should be listed");
    assert_eq!(listed.projects, reloaded.projects);

    // Saving back what the form shows succeeds instead of refusing the retired rows.
    let renamed = service
        .update(
            route.id,
            UpdateNotificationRoute {
                name: Some("Shop and blog, renamed".to_string()),
                projects: Some(reloaded.projects.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("the route should save with the rows it shows");
    assert_eq!(renamed.projects, reloaded.projects);
    assert!(provider_ids_for(
        &service,
        NotificationSeverity::Critical,
        notification_in(Some(shop), Some(shop_production), None)
    )
    .await
    .contains(&provider.id));

    test_db
        .cleanup_all_tables()
        .await
        .expect("soft delete test data should clean up");
}

async fn stored_enabled_columns(db: &DatabaseConnection, route_id: i32) -> (bool, bool) {
    let route = notification_routes::Entity::find_by_id(route_id)
        .one(db)
        .await
        .expect("route should load")
        .expect("route exists");
    (route.enabled, route.filtered_enabled)
}

/// What a binary from before the route filters delivers through: it reads
/// only `enabled` and ignores the filters.
async fn routes_an_older_binary_delivers_through(db: &DatabaseConnection) -> Vec<i32> {
    db.query_all(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT id FROM notification_routes WHERE enabled ORDER BY id".to_string(),
    ))
    .await
    .expect("routes should list")
    .into_iter()
    .map(|row| row.try_get::<i32>("", "id").expect("an id"))
    .collect()
}

/// A binary-only rollback leaves this schema under a binary that ignores
/// the filters: it must see a filtered route as disabled rather than
/// forward every project's notifications through it.
#[tokio::test]
async fn an_older_binary_never_delivers_through_a_filtered_route() {
    let mut test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let provider = notification_providers::ActiveModel {
        name: Set("Rollback Slack".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("provider should insert");
    let (project_id, _) = insert_project(db, "binary-rollback").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let create = |name: &str, projects: Vec<NotificationRouteProject>, sources: Vec<String>| {
        CreateNotificationRoute {
            name: name.to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![provider.id],
            projects,
            sources,
        }
    };
    let by_project = service
        .create(create("By project", vec![row(project_id, None)], vec![]))
        .await
        .expect("project route should create");
    let by_source = service
        .create(create("By source", vec![], vec!["uptime".to_string()]))
        .await
        .expect("source route should create");
    let everything = service
        .create(create("Everything", vec![], vec![]))
        .await
        .expect("unfiltered route should create");
    // The catch-all route of the provider was not created here; leave it out.
    let ours = [by_project.id, by_source.id, everything.id];

    assert!(by_project.enabled && by_source.enabled && everything.enabled);
    assert_eq!(
        stored_enabled_columns(db, by_project.id).await,
        (false, true)
    );
    assert_eq!(
        stored_enabled_columns(db, by_source.id).await,
        (false, true)
    );
    assert_eq!(
        stored_enabled_columns(db, everything.id).await,
        (true, false)
    );
    let older: Vec<i32> = routes_an_older_binary_delivers_through(db)
        .await
        .into_iter()
        .filter(|id| ours.contains(id))
        .collect();
    assert_eq!(older, vec![everything.id], "only the unfiltered route");

    // This binary still delivers through the filtered routes.
    let reached = service
        .coverage(
            NotificationSeverity::Error,
            &RouteQuery::partial(Some(project_id), None, Some(NotificationSource::Uptime)),
        )
        .await
        .expect("coverage should resolve")
        .route_ids;
    for id in ours {
        assert!(reached.contains(&id), "{id} in {reached:?}");
    }

    // Lifting the filter moves the state back to `enabled`; adding one moves it away.
    let lifted = service
        .update(
            by_source.id,
            UpdateNotificationRoute {
                sources: Some(vec![]),
                ..Default::default()
            },
        )
        .await
        .expect("filter should lift");
    assert!(lifted.enabled);
    assert_eq!(
        stored_enabled_columns(db, by_source.id).await,
        (true, false)
    );
    let narrowed = service
        .update(
            everything.id,
            UpdateNotificationRoute {
                projects: Some(vec![row(project_id, None)]),
                ..Default::default()
            },
        )
        .await
        .expect("filter should apply");
    assert!(narrowed.enabled);
    assert_eq!(
        stored_enabled_columns(db, everything.id).await,
        (false, true)
    );

    // Disabling a filtered route clears both columns.
    let disabled = service
        .update(
            by_project.id,
            UpdateNotificationRoute {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("route should disable");
    assert!(!disabled.enabled);
    assert_eq!(
        stored_enabled_columns(db, by_project.id).await,
        (false, false)
    );

    // An older binary reads only `enabled` and ignores the filters. Asked to
    // enable a filtered route, it is refused by the schema: enabled there,
    // the route would forward every project's notifications.
    let refused = db
        .execute_unprepared(&format!(
            "UPDATE notification_routes SET enabled = TRUE WHERE id = {}",
            by_project.id
        ))
        .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        stored_enabled_columns(db, by_project.id).await,
        (false, false)
    );
    let older: Vec<i32> = routes_an_older_binary_delivers_through(db)
        .await
        .into_iter()
        .filter(|id| *id == by_project.id)
        .collect();
    assert!(older.is_empty(), "{older:?}");

    test_db.cleanup().await;
}

/// A provider created by a caller confined to some projects starts with a
/// route for those projects. An older binary ignores the filter, so it must
/// find that route disabled; the starting route of a provider created by a
/// caller confined to nothing stays enabled for both.
#[tokio::test]
async fn an_older_binary_never_delivers_through_a_scoped_providers_starting_route() {
    let mut test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let (own, _) = insert_project(db, "scoped-rollback-own").await;
    let (other, _) = insert_project(db, "scoped-rollback-other").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let providers = crate::services::NotificationService::new(
        test_db.connection_arc(),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "scoped-provider-rollback",
        )),
    );
    let mut created = Vec::new();
    for (name, scope) in [
        ("member-hook", CatchAllScope::Projects(vec![own])),
        ("admin-hook", CatchAllScope::Global),
    ] {
        let (provider, route_created) = providers
            .add_provider_scoped(
                name.to_string(),
                "webhook".to_string(),
                serde_json::json!({"url": format!("https://hooks.example.com/{name}")}),
                true,
                &scope,
            )
            .await
            .expect("provider should create");
        assert!(route_created, "{name}");
        let routes = service
            .routes_using_provider(provider.id)
            .await
            .expect("routes load");
        assert_eq!(routes.len(), 1, "{name}");
        created.push((provider.id, routes[0].route_id));
    }
    let [(scoped_provider, scoped_route), (_, global_route)] = created[..] else {
        panic!("two providers were created");
    };

    assert_eq!(
        stored_enabled_columns(db, scoped_route).await,
        (false, true)
    );
    assert_eq!(
        stored_enabled_columns(db, global_route).await,
        (true, false)
    );
    let older = routes_an_older_binary_delivers_through(db).await;
    assert!(
        !older.contains(&scoped_route),
        "an older binary would send every project's notifications: {older:?}"
    );
    assert!(older.contains(&global_route), "{older:?}");

    // This binary shows it enabled and delivers its project, and no other.
    assert!(service.get(scoped_route).await.expect("route").enabled);
    for (project_id, reaches_scoped) in [(own, true), (other, false)] {
        let reached = service
            .coverage(
                NotificationSeverity::Error,
                &RouteQuery::partial(Some(project_id), None, None),
            )
            .await
            .expect("coverage should resolve")
            .route_ids;
        assert_eq!(
            reached.contains(&scoped_route),
            reaches_scoped,
            "{reached:?}"
        );
        assert!(reached.contains(&global_route), "{reached:?}");
    }

    // Renaming the provider renames the route without re-enabling it there.
    providers
        .update_provider(
            scoped_provider,
            crate::services::UpdateProviderRequest {
                name: Some("renamed-hook".to_string()),
                config: None,
                enabled: None,
                use_for_account_email: None,
            }
            .check_destination()
            .await,
        )
        .await
        .expect("rename")
        .expect("the provider exists");
    assert_eq!(
        stored_enabled_columns(db, scoped_route).await,
        (false, true)
    );

    test_db.cleanup().await;
}

/// Two providers and one route of `own` that delivers to the first, for the
/// tests that change a provider and a route at once.
async fn provider_change_fixture(
    test_db: &TestDatabase,
    slug: &str,
) -> (
    Arc<crate::services::NotificationService>,
    [i32; 2],
    [i32; 2],
    i32,
) {
    let db = test_db.db.as_ref();
    let (own, _) = insert_project(db, &format!("{slug}-own")).await;
    let (other, _) = insert_project(db, &format!("{slug}-other")).await;
    let providers = Arc::new(crate::services::NotificationService::new(
        test_db.connection_arc(),
        Arc::new(temps_core::EncryptionService::new_from_password(slug)),
    ));
    let mut ids = [0; 2];
    for (index, id) in ids.iter_mut().enumerate() {
        *id = providers
            .add_provider_scoped(
                format!("{slug}-{index}"),
                "webhook".to_string(),
                serde_json::json!({"url": "https://hooks.example.com/before"}),
                true,
                &CatchAllScope::Projects(Vec::new()),
            )
            .await
            .expect("provider should create")
            .0
            .id;
    }
    let route = NotificationRoutingService::new(test_db.connection_arc())
        .create(CreateNotificationRoute {
            name: format!("{slug} route"),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![ids[0]],
            projects: vec![row(own, None)],
            ..Default::default()
        })
        .await
        .expect("route should create");
    (providers, ids, [own, other], route.id)
}

/// The approved projects are compared under locks: a provider save or delete
/// that meets a route save still in progress, whether it adds a project to a
/// route of the provider or gives the provider another route, waits for it
/// and then refuses, instead of missing what is not committed yet.
#[tokio::test]
async fn a_provider_change_waits_for_a_route_save_in_progress_and_refuses() {
    use crate::error::NotificationError;
    use crate::services::{
        ProviderChangeApproval, ProviderChangeError, ProviderEditor, UpdateProviderRequest,
    };

    let mut test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let (providers, [provider, spare], [own, other], route) =
        provider_change_fixture(&test_db, "pending-route").await;
    // Not even an account that may decide who receives security notifications
    // changes a provider for a project it was not authorized for.
    let editor = ProviderEditor {
        name: "Ada".to_string(),
        ip_address: None,
        from_assistant: false,
        approval: ProviderChangeApproval::Projects(vec![own]),
        decides_security_destinations: true,
    };
    let foreign_route = NotificationRoutingService::new(test_db.connection_arc())
        .create(CreateNotificationRoute {
            name: "of the other project".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![spare],
            projects: vec![row(other, None)],
            ..Default::default()
        })
        .await
        .expect("route should create")
        .id;

    let gains_a_project = format!(
        "UPDATE notification_routes SET updated_at = NOW() WHERE id = {route}; \
         INSERT INTO notification_route_projects (route_id, project_id) VALUES ({route}, {other})"
    );
    let gains_a_route = format!(
        "INSERT INTO notification_route_providers (route_id, provider_id, created_at) \
         VALUES ({foreign_route}, {provider}, NOW())"
    );
    let undo = format!(
        "DELETE FROM notification_route_projects WHERE route_id = {route} AND project_id = {other}; \
         DELETE FROM notification_route_providers \
         WHERE route_id = {foreign_route} AND provider_id = {provider}"
    );
    for route_save in [&gains_a_project, &gains_a_route] {
        for delete in [false, true] {
            let pending = db.begin().await.expect("begin the route save");
            pending
                .execute_unprepared(route_save)
                .await
                .expect("the route save writes");
            let (service, editor) = (providers.clone(), editor.clone());
            let change = tokio::spawn(async move {
                if delete {
                    service.remove_provider(provider, &editor).await.map(|_| ())
                } else {
                    let update = UpdateProviderRequest {
                        name: None,
                        config: None,
                        enabled: Some(false),
                        use_for_account_email: None,
                    }
                    .check_destination()
                    .await;
                    service
                        .change_provider(provider, None, update, &editor)
                        .await
                        .map(|_| ())
                }
            });
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            assert!(
                !change.is_finished(),
                "the change must wait for the route save (delete: {delete}): {route_save}"
            );
            pending.commit().await.expect("commit the route save");
            let refused = change.await.expect("the change ends");
            assert!(
                matches!(refused, Err(ProviderChangeError::Write(NotificationError::ProviderProjectsChanged { provider_id })) if provider_id == provider),
                "delete: {delete}, {route_save}: {refused:?}"
            );
            let kept = providers
                .get_provider(provider)
                .await
                .expect("provider loads")
                .expect("the provider survives");
            assert!(kept.enabled, "a refused change writes nothing");
            db.execute_unprepared(&undo).await.expect("undo");
        }
    }

    // With the projects it was approved for, the change goes through.
    let saved = providers
        .change_provider(
            provider,
            None,
            UpdateProviderRequest {
                name: None,
                config: None,
                enabled: Some(false),
                use_for_account_email: None,
            }
            .check_destination()
            .await,
            &editor,
        )
        .await
        .expect("an approved change saves")
        .expect("the provider exists");
    assert!(!saved.provider.enabled);
    let neighbour = providers
        .get_provider(spare)
        .await
        .expect("provider loads")
        .expect("the other provider exists");
    assert!(
        neighbour.enabled,
        "the other project's provider is untouched"
    );

    test_db.cleanup().await;
}

/// A provider change locks the provider, then its routes. A route save must
/// take them in the same order: one that held its route while waiting for the
/// provider would deadlock with it.
#[tokio::test]
async fn a_route_save_waits_for_its_provider_without_holding_the_route() {
    let mut test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let (_, [provider, spare], _, route) = provider_change_fixture(&test_db, "lock-order").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());

    let provider_change = db.begin().await.expect("begin the provider change");
    provider_change
        .execute_unprepared(&format!(
            "SELECT id FROM notification_providers WHERE id = {provider} FOR UPDATE"
        ))
        .await
        .expect("lock the provider");
    let save = tokio::spawn(async move {
        service
            .update(
                route,
                UpdateNotificationRoute {
                    provider_ids: Some(vec![provider, spare]),
                    ..Default::default()
                },
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!save.is_finished(), "the route save waits for the provider");
    provider_change
        .execute_unprepared(&format!(
            "SELECT id FROM notification_routes WHERE id = {route} FOR UPDATE NOWAIT"
        ))
        .await
        .expect("the waiting route save must not hold its route");
    provider_change.commit().await.expect("commit");
    let saved = save
        .await
        .expect("the save ends")
        .expect("the route saves once the provider is free");
    assert_eq!(saved.provider_ids, vec![provider, spare]);

    test_db.cleanup().await;
}

#[tokio::test]
async fn route_filters_migration_applies_and_reverts() {
    let mut test_db = routing_test_database_or_skip!();
    let migrations = Migrator::migrations();
    let migration_index = migrations
        .iter()
        .position(|migration| migration.name() == "m20261225_000006_notification_route_filters")
        .expect("notification route filters migration must be registered");
    let migrations_to_remove = (migrations.len() - migration_index) as u32;
    let now = Utc::now();
    let provider = notification_providers::ActiveModel {
        name: Set("Existing Slack".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .expect("provider should insert");
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = service
        .create(CreateNotificationRoute {
            name: "Existing route".to_string(),
            enabled: true,
            min_severity: "warning".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![provider.id],
            sources: vec!["uptime".to_string()],
            ..Default::default()
        })
        .await
        .expect("route should create");
    let (project_id, _) = insert_project(test_db.db.as_ref(), "rollback").await;
    let project_route = service
        .create(CreateNotificationRoute {
            name: "One project".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![provider.id],
            projects: vec![row(project_id, None)],
            ..Default::default()
        })
        .await
        .expect("project route should create");
    let unfiltered_route = service
        .create(CreateNotificationRoute {
            name: "Everything".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![provider.id],
            ..Default::default()
        })
        .await
        .expect("unfiltered route should create");

    Migrator::down(test_db.db.as_ref(), Some(migrations_to_remove))
        .await
        .expect("route filters migration should revert");
    let columns: Vec<String> = test_db
        .db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = 'notification_routes'"
                .to_string(),
        ))
        .await
        .expect("columns should list")
        .into_iter()
        .map(|row| {
            row.try_get::<String>("", "column_name")
                .expect("column name")
        })
        .collect();
    assert!(!columns.contains(&"sources".to_string()), "{columns:?}");
    assert!(
        !columns.contains(&"project_filter".to_string()),
        "{columns:?}"
    );
    assert!(
        !columns.contains(&"filtered_enabled".to_string()),
        "{columns:?}"
    );
    assert!(notification_route_projects::Entity::find()
        .one(test_db.db.as_ref())
        .await
        .is_err());

    Migrator::up(test_db.db.as_ref(), None)
        .await
        .expect("route filters migration should apply again");
    let reapplied = service
        .get(route.id)
        .await
        .expect("route survives the round trip");
    assert!(
        reapplied.sources.is_empty(),
        "a reverted filter comes back unfiltered"
    );
    assert!(!reapplied.project_filter);
    assert_eq!(reapplied.provider_ids, vec![provider.id]);
    for filtered in [route.id, project_route.id] {
        assert!(
            !service.get(filtered).await.expect("route survives").enabled,
            "a route that lost its filters is disabled rather than widened to every project"
        );
    }
    assert!(
        service
            .get(unfiltered_route.id)
            .await
            .expect("route survives")
            .enabled,
        "a route without filters keeps forwarding"
    );
    assert!(
        test_db
            .db
            .execute_unprepared(&format!(
                "UPDATE notification_routes SET sources = ARRAY['backup'] WHERE id = {}",
                route.id
            ))
            .await
            .is_err(),
        "the CHECK refuses an unknown source"
    );
    assert!(
        test_db
            .db
            .execute_unprepared(&format!(
                "UPDATE notification_routes SET sources = ARRAY[]::TEXT[] WHERE id = {}",
                route.id
            ))
            .await
            .is_err(),
        "the CHECK refuses an empty filter, which would match nothing"
    );

    test_db.cleanup().await;
}

/// The rows of a deleted environment are stored but shown to nobody, and
/// forward again once the environment is restored. Replacing a route's
/// destinations retires them, so the restored environment is not forwarded
/// to a destination chosen for the projects the route showed; a save that
/// leaves the destinations alone keeps them, and a save checked against the
/// shown projects alone is refused.
#[tokio::test]
async fn replacing_destinations_retires_the_rows_of_deleted_environments() {
    let test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let insert_provider = |name: &'static str| notification_providers::ActiveModel {
        name: Set(name.to_string()),
        provider_type: Set("webhook".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let first = insert_provider("first").insert(db).await.expect("provider");
    let second = insert_provider("second")
        .insert(db)
        .await
        .expect("provider");
    let (shop, _) = insert_project(db, "retire-shop").await;
    let (blog, blog_production) = insert_project(db, "retire-blog").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = service
        .create(CreateNotificationRoute {
            name: "Shop and one environment of the blog".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![first.id],
            projects: vec![row(shop, None), row(blog, Some(blog_production))],
            ..Default::default()
        })
        .await
        .expect("route should create");
    let set_deleted = |deleted: bool| async move {
        let deleted_at = if deleted { "NOW()" } else { "NULL" };
        db.execute_unprepared(&format!(
            "UPDATE environments SET deleted_at = {deleted_at} WHERE id = {blog_production}"
        ))
        .await
        .expect("environment should update");
    };
    let blog_destinations = || {
        provider_ids_for(
            &service,
            NotificationSeverity::Critical,
            notification_in(Some(blog), Some(blog_production), None),
        )
    };
    set_deleted(true).await;

    let shown = service.get(route.id).await.expect("route should load");
    assert_eq!(shown.projects, vec![row(shop, None)]);
    assert_eq!(
        service
            .read_route(route.id)
            .await
            .expect("route should load")
            .authorized(),
        AuthorizedRouteProjects::new(true, vec![shop, blog]),
        "access is decided on the stored rows"
    );
    assert!(matches!(
        service
            .update_authorized(
                route.id,
                UpdateNotificationRoute {
                    provider_ids: Some(vec![second.id]),
                    ..Default::default()
                },
                &AuthorizedRouteProjects::new(true, vec![shop]),
            )
            .await,
        Err(NotificationRouteError::ProjectsChanged { .. })
    ));
    let scopes = service
        .routes_using_provider(first.id)
        .await
        .expect("routes load");
    assert_eq!(scopes[0].project_ids, vec![shop, blog], "{scopes:?}");

    // A rename leaves the destinations, and the row, alone.
    service
        .update(
            route.id,
            UpdateNotificationRoute {
                name: Some("Renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("the rename saves");
    set_deleted(false).await;
    assert_eq!(blog_destinations().await, HashSet::from([first.id]));

    // New destinations, chosen while only the shop was shown.
    set_deleted(true).await;
    let redirected = service
        .update(
            route.id,
            UpdateNotificationRoute {
                provider_ids: Some(vec![second.id]),
                ..Default::default()
            },
        )
        .await
        .expect("the destinations save");
    assert_eq!(redirected.projects, vec![row(shop, None)]);
    set_deleted(false).await;
    assert!(
        blog_destinations().await.is_empty(),
        "the restored environment is not forwarded to the new destination"
    );
    assert_eq!(
        service.get(route.id).await.expect("route").projects,
        vec![row(shop, None)]
    );

    test_db.cleanup_all_tables().await.ok();
}

/// A route's `updated_at` moves with every save, even two within the clock's
/// resolution, and a save naming an older one is refused without writing.
#[tokio::test]
async fn an_update_naming_an_older_updated_at_is_refused() {
    let test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let provider = notification_providers::ActiveModel {
        name: Set("hook".to_string()),
        provider_type: Set("webhook".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("provider");
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = service
        .create(CreateNotificationRoute {
            name: "Versioned".to_string(),
            enabled: true,
            min_severity: "debug".to_string(),
            max_severity: "emergency".to_string(),
            provider_ids: vec![provider.id],
            sources: vec!["uptime".to_string(), "platform".to_string()],
            ..Default::default()
        })
        .await
        .expect("route should create");
    // A clock that has not moved since the last save.
    let ahead = Utc::now() + chrono::Duration::hours(1);
    db.execute_unprepared(&format!(
        "UPDATE notification_routes SET updated_at = '{}' WHERE id = {}",
        ahead.to_rfc3339(),
        route.id
    ))
    .await
    .expect("route should update");
    let opened = service.get(route.id).await.expect("route").updated_at;

    let narrowed = service
        .update(
            route.id,
            UpdateNotificationRoute {
                sources: Some(vec!["uptime".to_string()]),
                expected_updated_at: Some(opened),
                ..Default::default()
            },
        )
        .await
        .expect("a save from the current state goes through");
    assert!(narrowed.updated_at > opened, "{narrowed:?}");

    let stale = service
        .update(
            route.id,
            UpdateNotificationRoute {
                sources: Some(vec![
                    "uptime".to_string(),
                    "platform".to_string(),
                    "cron_monitor".to_string(),
                ]),
                expected_updated_at: Some(opened),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(stale, Err(NotificationRouteError::RouteChanged { route_id }) if route_id == route.id),
        "{stale:?}"
    );
    let stored = service.get(route.id).await.expect("route");
    assert_eq!(stored.sources, vec![NotificationSource::Uptime]);
    assert_eq!(stored.updated_at, narrowed.updated_at);

    // Without one the save replaces, as an explicit replacement asks.
    service
        .update(
            route.id,
            UpdateNotificationRoute {
                name: Some("Versioned, renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("a save that names no version goes through");

    test_db.cleanup_all_tables().await.ok();
}

/// Projects are read in batches by id for a caller confined to some: deleted
/// ones are left out, and a named list keeps the read to those.
#[tokio::test]
async fn live_projects_are_read_in_id_order_batches() {
    let test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let mut ids = Vec::new();
    for slug in ["batch-one", "batch-two", "batch-three", "batch-four"] {
        ids.push(insert_project(db, slug).await.0);
    }
    db.execute_unprepared(&format!(
        "UPDATE projects SET is_deleted = TRUE WHERE id = {}",
        ids[1]
    ))
    .await
    .expect("project should soft-delete");
    let service = NotificationRoutingService::new(test_db.connection_arc());

    let first = service
        .live_project_ids_after(None, None, 2)
        .await
        .expect("projects load");
    assert_eq!(first, vec![ids[0], ids[2]]);
    let rest = service
        .live_project_ids_after(first.last().copied(), None, 2)
        .await
        .expect("projects load");
    assert_eq!(rest, vec![ids[3]]);
    let named = service
        .live_project_ids_after(None, Some(&[ids[3], ids[1], i32::MAX]), 10)
        .await
        .expect("projects load");
    assert_eq!(named, vec![ids[3]]);

    test_db.cleanup_all_tables().await.ok();
}

/// Keeps the notification it is given, as delivery reads it.
#[derive(Default)]
struct Kept(std::sync::Mutex<Option<crate::types::Notification>>);
#[async_trait::async_trait]
impl temps_core::notifications::NotificationService for Kept {
    async fn send_notification(
        &self,
        sent: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        *self.0.lock().expect("lock") = Some(crate::services::notification_from_core(sent));
        Ok(())
    }
    async fn send_email(
        &self,
        _: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(true)
    }
}
struct NoJobs;
#[async_trait::async_trait]
impl temps_core::JobQueue for NoJobs {
    async fn send(&self, _: temps_core::Job) -> Result<(), temps_core::jobs::QueueError> {
        Ok(())
    }
    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        unreachable!("nothing here reads jobs")
    }
}
/// The severity delivery routes the recovery of a `stored` alarm at, by
/// resolving one through the alarm service.
async fn recovery_routed_at(stored: &str) -> NotificationSeverity {
    let now = Utc::now();
    let alarm = temps_entities::alarms::Model {
        id: 1,
        project_id: None,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type: "outage".into(),
        severity: stored.into(),
        status: "firing".into(),
        title: "Synthetic outage".into(),
        message: None,
        metadata: None,
        fired_at: now,
        acknowledged_at: None,
        acknowledged_by: None,
        resolved_at: None,
        silenced_until: None,
        created_at: now,
        updated_at: now,
    };
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([[alarm.clone()], [alarm]])
        .into_connection();
    let kept = Arc::new(Kept::default());
    temps_alarms::AlarmService::new(Arc::new(db), kept.clone(), Arc::new(NoJobs))
        .resolve_alarm(1, None)
        .await
        .expect("the alarm resolves");
    let recovery = kept.0.lock().expect("lock").take();
    recovery.expect("a recovery was sent").effective_severity()
}

/// The all-clear of an alarm selects the routes its failure selected: a
/// critical-only route hears that a critical alarm recovered, and a
/// warning-only route does not.
#[tokio::test]
async fn a_recovery_selects_the_routes_of_its_alarms_severity() {
    for (stored, selected) in [("critical", 1), ("warning", 2), ("info", 3)] {
        let now = Utc::now();
        let routes = [(1, "critical"), (2, "warning"), (3, "info")].map(|(id, severity)| {
            notification_routes::Model {
                id,
                name: format!("{severity} only"),
                enabled: true,
                min_severity: severity.into(),
                max_severity: severity.into(),
                catch_all_provider_id: None,
                project_filter: false,
                sources: None,
                filtered_enabled: false,
                created_at: now,
                updated_at: now,
            }
        });
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([routes])
            .append_query_results([Vec::<notification_route_providers::Model>::new()])
            .into_connection();
        let (routed, _) = NotificationRoutingService::new(Arc::new(db))
            .routed_providers(Some(recovery_routed_at(stored).await), &RouteQuery::any())
            .await
            .expect("routing resolves");
        assert_eq!(routed, vec![selected], "recovery of a {stored} alarm");
    }
}
/// The same, down to the providers of stored routes.
#[tokio::test]
async fn a_recovery_reaches_the_providers_of_its_alarms_severity() {
    let test_db = routing_test_database_or_skip!();
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let now = Utc::now();
    let mut providers = Vec::new();
    for severity in ["critical", "warning"] {
        let provider = notification_providers::ActiveModel {
            name: Set(format!("Synthetic {severity}")),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("provider should insert");
        service
            .create(CreateNotificationRoute {
                name: format!("Synthetic {severity} only"),
                enabled: true,
                min_severity: severity.to_string(),
                max_severity: severity.to_string(),
                provider_ids: vec![provider.id],
                ..Default::default()
            })
            .await
            .expect("route should create");
        providers.push((severity, provider.id));
    }
    for (severity, provider) in providers {
        let reached: Vec<i32> = service
            .resolve_provider_models(recovery_routed_at(severity).await, &RouteQuery::any())
            .await
            .expect("routing resolves")
            .into_iter()
            .map(|reached| reached.id)
            .collect();
        assert_eq!(reached, vec![provider], "recovery of a {severity} alarm");
    }
}

/// Several alarms asked about at once are each counted as if asked alone:
/// severity range, project filter and disabled providers all apply per case.
#[tokio::test]
async fn destinations_of_several_alarms_are_counted_together() {
    let test_db = routing_test_database_or_skip!();
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let insert_provider = |name: &'static str, enabled: bool| notification_providers::ActiveModel {
        name: Set(name.to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(enabled),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let shop_channel = insert_provider("shop channel", true)
        .insert(db)
        .await
        .expect("provider");
    let muted = insert_provider("muted channel", false)
        .insert(db)
        .await
        .expect("provider");
    let blog_channel = insert_provider("blog channel", true)
        .insert(db)
        .await
        .expect("provider");
    let on_call = insert_provider("on call", true)
        .insert(db)
        .await
        .expect("provider");
    let (shop, _) = insert_project(db, "shop").await;
    let (blog, _) = insert_project(db, "blog").await;
    let service = NotificationRoutingService::new(test_db.connection_arc());
    let route = |name: &str, minimum: &str, maximum: &str, provider_ids: Vec<i32>, projects| {
        CreateNotificationRoute {
            name: name.to_string(),
            enabled: true,
            min_severity: minimum.to_string(),
            max_severity: maximum.to_string(),
            provider_ids,
            projects,
            sources: Vec::new(),
        }
    };
    for created in [
        route(
            "Shop, critical",
            "critical",
            "critical",
            vec![shop_channel.id, muted.id],
            vec![row(shop, None)],
        ),
        route(
            "Blog, warnings and errors",
            "warning",
            "error",
            vec![blog_channel.id],
            vec![row(blog, None)],
        ),
        route(
            "Everything critical",
            "critical",
            "emergency",
            vec![on_call.id, shop_channel.id],
            Vec::new(),
        ),
    ] {
        service.create(created).await.expect("route should create");
    }

    assert!(service
        .provider_counts(&[])
        .await
        .expect("no case is no read")
        .is_empty());

    let metric = Some(NotificationSource::MetricAlert);
    let critical = NotificationSeverity::Critical;
    let warning = NotificationSeverity::Warning;
    let cases = [
        (critical, notification_in(Some(shop), None, metric)),
        (warning, notification_in(Some(shop), None, metric)),
        (critical, notification_in(Some(blog), None, metric)),
        (warning, notification_in(Some(blog), None, metric)),
        (critical, notification_in(None, None, metric)),
    ];
    let counts = service
        .provider_counts(&cases)
        .await
        .expect("destinations should count");
    // Shop critical reaches its own channel (once, though two routes name
    // it) and on call, never the muted one; shop warnings reach nobody. Blog
    // critical is above its own route and reaches the two of the route for
    // everything critical, as does a critical alarm without a project.
    assert_eq!(counts, vec![2, 0, 2, 1, 2]);
    for ((severity, query), count) in cases.iter().zip(&counts) {
        let alone = service
            .resolve_provider_models(*severity, query)
            .await
            .expect("routing should resolve")
            .len();
        assert_eq!(
            *count, alone,
            "asked together or alone, the answer is the same"
        );
    }
}
