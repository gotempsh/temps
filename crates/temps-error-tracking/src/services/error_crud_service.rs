// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait,
    FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Statement,
    TransactionTrait,
};
use std::collections::HashMap;
use std::sync::Arc;
use temps_entities::{deployments, error_events, error_groups};

use super::group_workflow::count_event::clear_ignore_users_many;
use super::group_workflow::{IgnoreConditions, StatusWrite};
use super::types::{
    ErrorEventDomain, ErrorGroupDeploymentSummary, ErrorGroupDomain, ErrorTrackingError,
};

/// Aggregate counts of events and distinct affected users for one error group in a time window.
#[derive(FromQueryResult)]
struct ErrorGroupRangeAggregate {
    error_group_id: i32,
    events_in_range: i64,
    affected_users: i64,
}

/// Service for CRUD operations on error groups and events
pub struct ErrorCRUDService {
    db: Arc<DatabaseConnection>,
}

impl ErrorCRUDService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Convert error_events::Model to ErrorEventDomain by extracting from JSONB
    fn to_domain(event: error_events::Model) -> ErrorEventDomain {
        use temps_entities::error_events::ErrorEventData;

        // Parse structured data from JSONB
        let data = event
            .data
            .as_ref()
            .and_then(ErrorEventData::from_json_value);

        ErrorEventDomain {
            id: event.id,
            error_group_id: event.error_group_id,
            fingerprint_hash: event.fingerprint_hash,
            timestamp: event.timestamp,
            source: event.source,
            exception_type: event.exception_type,
            exception_value: event.exception_value,

            // Extract from nested data structures
            stack_trace: data
                .as_ref()
                .and_then(|d| d.stack_trace.as_ref())
                .and_then(|st| serde_json::to_value(st).ok()),

            // Request context
            url: data.as_ref().and_then(|d| d.request.as_ref()?.url.clone()),
            user_agent: data
                .as_ref()
                .and_then(|d| d.request.as_ref()?.user_agent.clone()),
            referrer: data
                .as_ref()
                .and_then(|d| d.request.as_ref()?.referrer.clone()),
            method: data
                .as_ref()
                .and_then(|d| d.request.as_ref()?.method.clone()),
            headers: data
                .as_ref()
                .and_then(|d| d.request.as_ref()?.headers.clone()),
            request_cookies: data
                .as_ref()
                .and_then(|d| d.request.as_ref()?.cookies.clone()),
            request_query_string: data
                .as_ref()
                .and_then(|d| d.request.as_ref()?.query_string.clone()),
            request_data: data
                .as_ref()
                .and_then(|d| d.request.as_ref()?.post_data.clone()),
            request_context: data
                .as_ref()
                .and_then(|d| d.sentry.as_ref()?.get("request").cloned()),

            // User context
            user_id: data.as_ref().and_then(|d| d.user.as_ref()?.user_id.clone()),
            user_email: data.as_ref().and_then(|d| d.user.as_ref()?.email.clone()),
            user_username: data
                .as_ref()
                .and_then(|d| d.user.as_ref()?.username.clone()),
            user_ip_address: data
                .as_ref()
                .and_then(|d| d.user.as_ref()?.ip_address.clone()),
            user_segment: data.as_ref().and_then(|d| d.user.as_ref()?.segment.clone()),
            session_id: data
                .as_ref()
                .and_then(|d| d.user.as_ref()?.session_id.clone()),
            user_context: data.as_ref().and_then(|d| d.user.as_ref()?.custom.clone()),

            // Device context
            browser: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.browser.clone()),
            browser_version: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.browser_version.clone()),
            operating_system: data.as_ref().and_then(|d| d.device.as_ref()?.os.clone()),
            operating_system_version: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.os_version.clone()),
            device_type: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.device_type.clone()),
            screen_width: data.as_ref().and_then(|d| d.device.as_ref()?.screen_width),
            screen_height: data.as_ref().and_then(|d| d.device.as_ref()?.screen_height),
            viewport_width: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.viewport_width),
            viewport_height: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.viewport_height),
            locale: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.locale.clone()),
            timezone: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.timezone.clone()),
            os_name: data.as_ref().and_then(|d| d.device.as_ref()?.os.clone()),
            os_version: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.os_version.clone()),
            os_build: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.os_build.clone()),
            os_kernel_version: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.os_kernel_version.clone()),
            device_arch: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.device_arch.clone()),
            device_processor_count: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.processor_count),
            device_processor_frequency: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.processor_frequency),
            device_memory_size: data.as_ref().and_then(|d| d.device.as_ref()?.memory_size),
            device_free_memory: data.as_ref().and_then(|d| d.device.as_ref()?.free_memory),
            device_boot_time: data
                .as_ref()
                .and_then(|d| d.device.as_ref()?.boot_time.as_ref())
                .and_then(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .ok()
                        .map(|dt| dt.to_utc())
                }),

            // Environment context
            release_version: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.release.clone()),
            build_number: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.build.clone()),
            server_name: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.server_name.clone()),
            environment: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.environment.clone()),
            sdk_name: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.sdk_name.clone()),
            sdk_version: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.sdk_version.clone()),
            sdk_integrations: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.sdk_integrations.as_ref())
                .and_then(|v| serde_json::to_value(v).ok()),
            platform: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.platform.clone()),
            runtime_name: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.runtime_name.clone()),
            runtime_version: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.runtime_version.clone()),
            app_start_time: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.app_start_time.as_ref())
                .and_then(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .ok()
                        .map(|dt| dt.to_utc())
                }),
            app_memory: data
                .as_ref()
                .and_then(|d| d.environment.as_ref()?.app_memory),

            // Trace context
            transaction_name: data
                .as_ref()
                .and_then(|d| d.trace.as_ref()?.transaction.clone()),
            breadcrumbs: data
                .as_ref()
                .and_then(|d| d.trace.as_ref()?.breadcrumbs.as_ref())
                .and_then(|v| serde_json::to_value(v).ok()),
            extra_context: data.as_ref().and_then(|d| d.trace.as_ref()?.extra.clone()),
            contexts: data
                .as_ref()
                .and_then(|d| d.trace.as_ref()?.contexts.clone()),

            project_id: event.project_id,
            environment_id: event.environment_id,
            deployment_id: event.deployment_id,
            visitor_id: event.visitor_id,
            ip_geolocation_id: event.ip_geolocation_id,

            // Raw JSONB data (full transparency)
            data: event.data,

            created_at: event.created_at,
        }
    }

    /// List error groups with filtering and pagination.
    ///
    /// When both `start_date` and `end_date` are supplied, only groups that have at least one
    /// `error_events` row with `timestamp` in `[start_date, end_date]` are returned.  The query
    /// against `error_events` is always time-bounded so it uses the hypertable indexes safely.
    ///
    /// The returned `ErrorGroupDomain` items will have `events_in_range` and `affected_users`
    /// set (for the current page only) when a date range is provided; they are `None` otherwise.
    #[allow(clippy::too_many_arguments)]
    pub async fn list_error_groups(
        &self,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
        status_filter: Option<String>,
        environment_id: Option<i32>,
        sort_by: Option<String>,
        sort_order: Option<String>,
        start_date: Option<DateTime<Utc>>,
        end_date: Option<DateTime<Utc>>,
        refine: &super::types::GroupListRefinement,
    ) -> Result<(Vec<ErrorGroupDomain>, u64), ErrorTrackingError> {
        let page = temps_core::pagination::clamp_page(page);
        let page_size = page_size.unwrap_or(20).clamp(1, 100);

        // A group merged into another one is not its own issue any more: it
        // keeps its events and count so an unmerge is exact, but the list
        // shows the surviving group (ADR 111, D1.2). A search for a group's
        // exact short ID is the exception below: it finds that group even
        // when it is merged, so "Fixes SHOP-12" and `errors unmerge
        // --group-id SHOP-12` still reach it.
        let mut query =
            error_groups::Entity::find().filter(error_groups::Column::ProjectId.eq(project_id));
        let mut visible =
            sea_orm::Condition::any().add(error_groups::Column::MergedIntoGroupId.is_null());

        // Apply filters
        if let Some(status) = status_filter.as_deref() {
            query = query.filter(error_groups::Column::Status.eq(status));
        }

        if let Some(env_id) = environment_id {
            query = query.filter(super::group_environments::seen_in(env_id));
        }

        if let Some(assignee) = refine.assignee {
            query = query.filter(assignee.condition());
        }
        if let Some(issue_type) = refine.issue_type.as_deref() {
            if !["error", "performance"].contains(&issue_type) {
                return Err(ErrorTrackingError::Validation(format!(
                    "issue type '{issue_type}' must be error or performance"
                )));
            }
            query = query.filter(error_groups::Column::IssueType.eq(issue_type));
        }
        if let Some(search) = refine.search.as_deref().filter(|s| !s.trim().is_empty()) {
            use sea_orm::sea_query::extension::postgres::PgExpr;
            use sea_orm::sea_query::Expr;
            if search.chars().count() > super::group_workflow::BULK_SEARCH_MAX_CHARS {
                return Err(ErrorTrackingError::Validation(format!(
                    "search is longer than {} characters",
                    super::group_workflow::BULK_SEARCH_MAX_CHARS
                )));
            }
            let pattern = super::group_workflow::like_pattern(search);
            let mut any = sea_orm::Condition::any()
                .add(Expr::col(error_groups::Column::Title).ilike(pattern.clone()))
                .add(Expr::col(error_groups::Column::ErrorType).ilike(pattern.clone()))
                .add(Expr::col(error_groups::Column::MessageTemplate).ilike(pattern));
            // A short ID (`APP-12`) finds its group, and ranks it first:
            // other groups whose text mentions the ID may be seen more
            // recently, and a lookup reads only the first page.
            if let Some((prefix, number)) = super::group_workflow::short_id::search_short_id(search)
            {
                let exact = || {
                    Expr::cust_with_values(
                        "COALESCE(short_id_number = $1 AND EXISTS (SELECT 1 FROM projects p \
                         WHERE p.id = error_groups.project_id AND upper(p.slug) = $2), FALSE)",
                        [
                            sea_orm::Value::from(number),
                            sea_orm::Value::from(prefix.clone()),
                        ],
                    )
                };
                any = any.add(exact());
                visible = visible.add(exact());
                query = query.order_by_desc(exact());
            }
            query = query.filter(any);
        }
        query = query.filter(visible);

        // Apply time-range filter: restrict to groups that have at least one event in the window.
        // The inner query is always time-bounded to keep hypertable lookups safe.
        let date_range = match (start_date, end_date) {
            (Some(start), Some(end)) => Some((start, end)),
            _ => None,
        };

        if let Some((start, end)) = date_range {
            let candidate_ids = self
                .get_candidate_group_ids(project_id, start, end, environment_id)
                .await?;
            if candidate_ids.is_empty() {
                return Ok((vec![], 0));
            }
            query = query.filter(error_groups::Column::Id.is_in(candidate_ids));
        }

        // Apply sorting (default: last_seen DESC)
        match sort_by.as_deref() {
            Some("first_seen") => {
                query = match sort_order.as_deref() {
                    Some("asc") => query.order_by_asc(error_groups::Column::FirstSeen),
                    _ => query.order_by_desc(error_groups::Column::FirstSeen),
                };
            }
            Some("total_count" | "events_in_range") => {
                query = match sort_order.as_deref() {
                    Some("asc") => query.order_by_asc(error_groups::Column::TotalCount),
                    _ => query.order_by_desc(error_groups::Column::TotalCount),
                };
            }
            _ => {
                // Default: last_seen DESC (most recent errors first)
                query = query.order_by_desc(error_groups::Column::LastSeen);
            }
        }

        let paginator = query.clone().paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let groups = if let (Some((start, end)), Some("events_in_range")) =
            (date_range, sort_by.as_deref())
        {
            let ids = self
                .get_range_sorted_group_ids(
                    query.clone(),
                    project_id,
                    start,
                    end,
                    environment_id,
                    sort_order.as_deref(),
                    page,
                    page_size,
                )
                .await?;
            if ids.is_empty() {
                vec![]
            } else {
                let positions: HashMap<i32, usize> = ids
                    .iter()
                    .enumerate()
                    .map(|(index, id)| (*id, index))
                    .collect();
                let mut rows = query
                    .filter(error_groups::Column::Id.is_in(ids))
                    .all(self.db.as_ref())
                    .await?;
                rows.sort_by_key(|row| positions.get(&row.id).copied().unwrap_or(usize::MAX));
                rows
            }
        } else {
            paginator
                .fetch_page(temps_core::config::page_index(page))
                .await?
        };

        let assignees: Vec<(i32, super::group_workflow::Assignee)> = groups
            .iter()
            .filter_map(|g| super::group_workflow::Assignee::of_group(g).map(|a| (g.id, a)))
            .collect();
        let mut domain_groups: Vec<ErrorGroupDomain> = groups
            .into_iter()
            .map(|group| ErrorGroupDomain {
                ignore: super::types::GroupIgnoreState::from_group(&group),
                resolution: super::types::GroupResolutionState::from_group(&group),
                issue_type: group.issue_type.clone(),
                assignee: None,
                id: group.id,
                short_id_number: group.short_id_number,
                short_id: None,
                title: group.title,
                error_type: group.error_type,
                message_template: group.message_template,
                first_seen: group.first_seen,
                last_seen: group.last_seen,
                total_count: group.total_count,
                status: group.status,
                assigned_to: group.assigned_to,
                merged_into_group_id: group.merged_into_group_id,
                project_id: group.project_id,
                environment_id: group.environment_id,
                deployment_id: group.deployment_id,
                visitor_id: group.visitor_id,
                created_at: group.created_at,
                updated_at: group.updated_at,
                events_in_range: None,
                affected_users: None,
                deployment: None,
            })
            .collect();

        // Assignee names for the page, in at most two queries.
        if !assignees.is_empty() {
            let keys: Vec<super::group_workflow::Assignee> =
                assignees.iter().map(|(_, a)| *a).collect();
            let names =
                super::group_workflow::assignee::load_assignees(self.db.as_ref(), &keys).await?;
            let by_group: HashMap<i32, super::group_workflow::Assignee> =
                assignees.into_iter().collect();
            for group in &mut domain_groups {
                group.assignee = by_group.get(&group.id).and_then(|a| names.get(a)).cloned();
            }
        }

        // Compute per-group windowed aggregates for the current page only.
        // Only runs when a date range was requested, never unbounded against error_events.
        if let Some((start, end)) = date_range {
            let group_ids: Vec<i32> = domain_groups.iter().map(|g| g.id).collect();
            if !group_ids.is_empty() {
                let aggregates = self
                    .compute_range_aggregates(project_id, &group_ids, start, end, environment_id)
                    .await?;
                let agg_map: HashMap<i32, (i64, i64)> = aggregates
                    .into_iter()
                    .map(|a| (a.error_group_id, (a.events_in_range, a.affected_users)))
                    .collect();
                for group in &mut domain_groups {
                    let (events, users) = agg_map.get(&group.id).copied().unwrap_or((0, 0));
                    group.events_in_range = Some(events);
                    group.affected_users = Some(users);
                }
            }
        }

        // Resolve `deployment_id` -> commit info for the current page only. `deployments` is a
        // small regular table (not a hypertable), and the lookup is bounded by page size, so
        // this is independent of the date-range filter above.
        let deployment_ids: Vec<i32> = domain_groups
            .iter()
            .filter_map(|g| g.deployment_id)
            .collect();
        if !deployment_ids.is_empty() {
            let deployment_map = self.resolve_deployments(&deployment_ids).await?;
            for group in &mut domain_groups {
                if let Some(dep_id) = group.deployment_id {
                    group.deployment = deployment_map.get(&dep_id).cloned();
                }
            }
        }

        super::group_workflow::short_id::attach_short_ids(self.db.as_ref(), &mut domain_groups)
            .await?;
        super::group_workflow::auto_resolve::attach_auto_resolution(
            self.db.as_ref(),
            &mut domain_groups,
        )
        .await?;
        Ok((domain_groups, total))
    }

    /// Batch-resolve deployment IDs to lightweight commit summaries. Not N+1 — one query for
    /// however many distinct deployment IDs appear on the current page (bounded by page size).
    async fn resolve_deployments(
        &self,
        deployment_ids: &[i32],
    ) -> Result<HashMap<i32, ErrorGroupDeploymentSummary>, ErrorTrackingError> {
        let rows = deployments::Entity::find()
            .filter(deployments::Column::Id.is_in(deployment_ids.to_vec()))
            .all(self.db.as_ref())
            .await?;

        Ok(rows
            .into_iter()
            .map(|d| {
                (
                    d.id,
                    ErrorGroupDeploymentSummary {
                        id: d.id,
                        commit_hash: d.commit_sha,
                        commit_message: d.commit_message,
                        branch: d.branch_ref,
                    },
                )
            })
            .collect())
    }

    /// Return the set of `error_group_id` values that have at least one event in the given
    /// time window for the project (and optionally a specific environment), themselves or
    /// through a group merged into them.
    ///
    /// Always time-bounded — safe to call against the TimescaleDB hypertable.
    async fn get_candidate_group_ids(
        &self,
        project_id: i32,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        environment_id: Option<i32>,
    ) -> Result<Vec<i32>, ErrorTrackingError> {
        #[derive(FromQueryResult)]
        struct ErrorGroupIdRow {
            error_group_id: i32,
        }

        let rows = ErrorGroupIdRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
                WITH own AS (
                    SELECT DISTINCT error_group_id
                    FROM error_events
                    WHERE project_id = $1
                        AND timestamp >= $2
                        AND timestamp <= $3
                        AND ($4::int IS NULL OR environment_id = $4)
                )
                SELECT error_group_id FROM own
                UNION
                SELECT g.merged_into_group_id
                FROM own JOIN error_groups g ON g.id = own.error_group_id
                WHERE g.merged_into_group_id IS NOT NULL
            "#,
            [
                project_id.into(),
                start.into(),
                end.into(),
                environment_id.into(),
            ],
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(rows.into_iter().map(|r| r.error_group_id).collect())
    }

    /// Page error groups by the same time-bounded event count returned to the UI.
    /// This must run in SQL before pagination; sorting just the fetched page is incorrect.
    ///
    /// `filtered` is the list query with every filter applied (status,
    /// environment, assignee, issue type, search, merged groups), so the page
    /// holds only groups the list would show and matches its total.
    #[allow(clippy::too_many_arguments)]
    async fn get_range_sorted_group_ids(
        &self,
        filtered: sea_orm::Select<error_groups::Entity>,
        project_id: i32,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        environment_id: Option<i32>,
        sort_order: Option<&str>,
        page: u64,
        page_size: u64,
    ) -> Result<Vec<i32>, ErrorTrackingError> {
        use sea_orm::sea_query::{Alias, Expr, JoinType, Order, Query};
        use sea_orm::{QuerySelect, QueryTrait};

        #[derive(FromQueryResult)]
        struct ErrorGroupIdRow {
            id: i32,
        }

        let events = Alias::new("e");
        let counts = Alias::new("range_counts");
        let group_id = Alias::new("error_group_id");
        let event_count = Alias::new("event_count");

        let mut count_query = Query::select();
        count_query
            .column((events.clone(), group_id.clone()))
            .expr_as(Expr::cust("COUNT(*)"), event_count.clone())
            .from_as(Alias::new("error_events"), events.clone())
            .and_where(Expr::col((events.clone(), Alias::new("project_id"))).eq(project_id))
            .and_where(Expr::col((events.clone(), Alias::new("timestamp"))).gte(start))
            .and_where(Expr::col((events.clone(), Alias::new("timestamp"))).lte(end))
            .group_by_col((events.clone(), group_id.clone()));
        if let Some(env_id) = environment_id {
            count_query
                .and_where(Expr::col((events.clone(), Alias::new("environment_id"))).eq(env_id));
        }

        // An event counts for its own group and for the one that group was
        // merged into. The list query keeps whichever of them it shows.
        let own = Alias::new("own_counts");
        let source = Alias::new("source");
        let rolled = Alias::new("rolled_counts");
        let mut roll_query = Query::select();
        roll_query
            .expr_as(
                Expr::cust("unnest(ARRAY[source.id, source.merged_into_group_id])"),
                group_id.clone(),
            )
            .column((own.clone(), event_count.clone()))
            .from_subquery(count_query, own.clone())
            .join_as(
                JoinType::InnerJoin,
                error_groups::Entity,
                source.clone(),
                Expr::col((source, error_groups::Column::Id)).equals((own, group_id.clone())),
            );
        let mut count_query = Query::select();
        count_query
            .column((rolled.clone(), group_id.clone()))
            .expr_as(Expr::cust("SUM(event_count)"), event_count.clone())
            .from_subquery(roll_query, rolled.clone())
            .group_by_col((rolled, group_id.clone()));

        let offset = page.saturating_sub(1).saturating_mul(page_size);
        let order = if sort_order == Some("asc") {
            Order::Asc
        } else {
            Order::Desc
        };
        let mut statement = filtered
            .select_only()
            .column(error_groups::Column::Id)
            .into_query();
        statement
            .clear_order_by()
            .join_subquery(
                JoinType::InnerJoin,
                count_query,
                counts.clone(),
                Expr::col((counts.clone(), group_id))
                    .equals((error_groups::Entity, error_groups::Column::Id)),
            )
            .order_by((counts, event_count), order)
            .order_by((error_groups::Entity, error_groups::Column::Id), Order::Asc)
            .limit(page_size)
            .offset(offset);

        let rows = ErrorGroupIdRow::find_by_statement(DatabaseBackend::Postgres.build(&statement))
            .all(self.db.as_ref())
            .await?;
        Ok(rows.into_iter().map(|row| row.id).collect())
    }

    /// Compute `events_in_range` and `affected_users` for a specific set of group IDs within
    /// the given time window.  Runs a single aggregation query — not N+1 per group.  Like a
    /// group's total, both include the events of the groups merged into it.
    ///
    /// `COUNT(DISTINCT visitor_id)` inherently skips NULLs in PostgreSQL.
    async fn compute_range_aggregates(
        &self,
        project_id: i32,
        group_ids: &[i32],
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        environment_id: Option<i32>,
    ) -> Result<Vec<ErrorGroupRangeAggregate>, ErrorTrackingError> {
        if group_ids.is_empty() {
            return Ok(vec![]);
        }

        // Page size is capped at 100, so the list of IDs is bounded.
        let sql = r#"
            SELECT
                counted.survivor AS error_group_id,
                COUNT(*) AS events_in_range,
                COUNT(DISTINCT e.visitor_id) AS affected_users
            FROM (
                SELECT id AS source, id AS survivor FROM error_groups WHERE id = ANY($4::int[])
                UNION ALL
                SELECT id, merged_into_group_id FROM error_groups
                WHERE merged_into_group_id = ANY($4::int[])
            ) counted
            JOIN error_events e ON e.error_group_id = counted.source
            WHERE e.project_id = $1
                AND e.timestamp >= $2
                AND e.timestamp <= $3
                AND ($5::int IS NULL OR e.environment_id = $5)
            GROUP BY counted.survivor
        "#;
        let params: Vec<sea_orm::Value> = vec![
            project_id.into(),
            start.into(),
            end.into(),
            group_ids.to_vec().into(),
            environment_id.into(),
        ];

        ErrorGroupRangeAggregate::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            params,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(ErrorTrackingError::Database)
    }

    /// Get error group by ID
    pub async fn get_error_group(
        &self,
        group_id: i32,
        project_id: i32,
    ) -> Result<ErrorGroupDomain, ErrorTrackingError> {
        let group = error_groups::Entity::find_by_id(group_id)
            .filter(error_groups::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(ErrorTrackingError::GroupNotFound)?;

        let deployment = if let Some(dep_id) = group.deployment_id {
            self.resolve_deployments(&[dep_id]).await?.remove(&dep_id)
        } else {
            None
        };

        let mut resolution = super::types::GroupResolutionState::from_group(&group);
        if let Some(state) = resolution.as_mut() {
            if let Some(release_id) = state.after_release_id {
                state.after_release = super::group_workflow::next_release::release_versions(
                    self.db.as_ref(),
                    &[release_id],
                )
                .await?
                .remove(&release_id);
            }
        }

        let assignee = match super::group_workflow::Assignee::of_group(&group) {
            Some(key) => super::group_workflow::assignee::load_assignees(self.db.as_ref(), &[key])
                .await?
                .remove(&key),
            None => None,
        };

        let mut domain = ErrorGroupDomain {
            ignore: super::types::GroupIgnoreState::from_group(&group),
            resolution,
            issue_type: group.issue_type.clone(),
            assignee,
            id: group.id,
            short_id_number: group.short_id_number,
            short_id: None,
            title: group.title,
            error_type: group.error_type,
            message_template: group.message_template,
            first_seen: group.first_seen,
            last_seen: group.last_seen,
            total_count: group.total_count,
            status: group.status,
            assigned_to: group.assigned_to,
            merged_into_group_id: group.merged_into_group_id,
            project_id: group.project_id,
            environment_id: group.environment_id,
            deployment_id: group.deployment_id,
            visitor_id: group.visitor_id,
            created_at: group.created_at,
            updated_at: group.updated_at,
            events_in_range: None,
            affected_users: None,
            deployment,
        };
        super::group_workflow::short_id::attach_short_ids(
            self.db.as_ref(),
            std::slice::from_mut(&mut domain),
        )
        .await?;
        super::group_workflow::auto_resolve::attach_auto_resolution(
            self.db.as_ref(),
            std::slice::from_mut(&mut domain),
        )
        .await?;
        Ok(domain)
    }

    /// Update an error group's status, and its ignore conditions with it.
    ///
    /// Every status write sets the ignore conditions (ADR 111, D1.3): an
    /// `ignored` write records `ignore`, any other write clears them, and the
    /// users counted for an earlier ignore are forgotten.
    pub async fn update_error_group_status(
        &self,
        group_id: i32,
        project_id: i32,
        status: String,
        ignore: Option<IgnoreConditions>,
        resolution: super::group_workflow::ReleaseResolution,
    ) -> Result<Option<String>, ErrorTrackingError> {
        let status = canonical_group_status(&status)?;
        IgnoreConditions::check_for_status(ignore.as_ref(), status, Utc::now())?;
        resolution.check_for_status(status)?;

        resolution.prepare(self.db.as_ref(), project_id).await?;
        let tx = self.db.begin().await?;
        let (after_release, fix_release) = resolution.targets(&tx, project_id).await?;
        let write = StatusWrite::new(status, ignore.unwrap_or_default())
            .with_release(after_release.map(|r| r.id))
            .with_fix_release(fix_release.clone());
        let mut values: Vec<sea_orm::Value> = vec![group_id.into(), project_id.into()];
        let set = write.set_clause(&mut values);
        let updated = tx
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!("UPDATE error_groups SET {set} WHERE id = $1 AND project_id = $2"),
                values,
            ))
            .await?
            .rows_affected();
        if updated == 0 {
            return Err(ErrorTrackingError::GroupNotFound);
        }
        clear_ignore_users_many(&tx, &[group_id]).await?;
        tx.commit().await?;
        Ok(fix_release)
    }

    /// List error events for a specific group
    pub async fn list_error_events(
        &self,
        group_id: i32,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<(Vec<ErrorEventDomain>, u64), ErrorTrackingError> {
        self.list_error_events_filtered(
            group_id,
            project_id,
            page,
            page_size,
            &super::types::ErrorEventFilter::default(),
        )
        .await
    }

    pub async fn list_error_events_filtered(
        &self,
        group_id: i32,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
        filter: &super::types::ErrorEventFilter,
    ) -> Result<(Vec<ErrorEventDomain>, u64), ErrorTrackingError> {
        if filter
            .user_id
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 1024)
            || filter
                .tag_key
                .as_ref()
                .is_some_and(|s| s.is_empty() || s.len() > 1024)
            || filter.tag_value.as_ref().is_some_and(|s| s.len() > 4096)
            || filter.tag_key.is_some() != filter.tag_value.is_some()
        {
            return Err(ErrorTrackingError::Validation(
                "Metadata filters exceed limits, or tag_key/tag_value are not paired".into(),
            ));
        }
        let page = temps_core::pagination::clamp_page(page);
        let page_size = page_size.unwrap_or(20).clamp(1, 100);

        let mut query = error_events::Entity::find()
            .filter(error_events::Column::ErrorGroupId.eq(group_id))
            .filter(error_events::Column::ProjectId.eq(project_id))
            .order_by_desc(error_events::Column::Timestamp);

        if let Some(user_id) = &filter.user_id {
            query = query.filter(sea_orm::sea_query::Expr::cust_with_values(
                "data #>> '{user,user_id}' = $1",
                [user_id.clone()],
            ));
        }
        if let (Some(key), Some(value)) = (&filter.tag_key, &filter.tag_value) {
            let object = serde_json::json!({(key):value}).to_string();
            query = query.filter(sea_orm::sea_query::Expr::cust_with_values(
                "(data #> '{trace,extra,tags}' @> CAST($1 AS jsonb) OR EXISTS (SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(data #> '{trace,extra,tags}')='array' THEN data #> '{trace,extra,tags}' ELSE '[]'::jsonb END) AS tag WHERE tag->>0=$2 AND tag->>1=$3))",
                [object, key.clone(), value.clone()],
            ));
        }
        let paginator = query.paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let events = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        let domain_events = events.into_iter().map(Self::to_domain).collect();

        Ok((domain_events, total))
    }

    /// Get a specific error event by ID
    pub async fn get_error_event_by_ids(
        &self,
        event_id: i64,
        group_id: i32,
        project_id: i32,
    ) -> Result<ErrorEventDomain, ErrorTrackingError> {
        let event = error_events::Entity::find_by_id(event_id)
            .filter(error_events::Column::ErrorGroupId.eq(group_id))
            .filter(error_events::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(ErrorTrackingError::EventNotFound)?;

        Ok(Self::to_domain(event))
    }

    /// The stored exception type and data of the group's newest event, for
    /// checking whether a ProGuard mapping uploaded since changes the type.
    pub async fn latest_event_type_and_data(
        &self,
        group_id: i32,
        project_id: i32,
    ) -> Result<Option<(String, serde_json::Value)>, ErrorTrackingError> {
        let latest: Option<(String, Option<serde_json::Value>)> = error_events::Entity::find()
            .select_only()
            .column(error_events::Column::ExceptionType)
            .column(error_events::Column::Data)
            .filter(error_events::Column::ErrorGroupId.eq(group_id))
            .filter(error_events::Column::ProjectId.eq(project_id))
            .order_by_desc(error_events::Column::Timestamp)
            .into_tuple()
            .one(self.db.as_ref())
            .await?;
        Ok(latest.and_then(|(exception_type, data)| data.map(|data| (exception_type, data))))
    }

    /// Give the group the exception type `to` that a ProGuard mapping
    /// uploaded after its crashes revealed for `from`, and the title that
    /// goes with it (`Type: message`). Only a group still named `from` is
    /// changed, so it happens once and never undoes a newer name. True when
    /// the group changed.
    pub async fn adopt_deobfuscated_type(
        &self,
        project_id: i32,
        group_id: i32,
        from: &str,
        to: &str,
    ) -> Result<bool, ErrorTrackingError> {
        Ok(rename_deobfuscated_group(self.db.as_ref(), project_id, group_id, from, to).await?)
    }

    /// The newest event of `project_id` stored in the last
    /// [`SDK_EVENT_LOOKUP_DAYS`] days that an SDK reported with
    /// `sdk_event_id` (32 hex digits, with or without dashes, any case),
    /// through the `error_events_sdk_identity` index.
    ///
    /// The window is what keeps the lookup an index read: the index exists
    /// only on chunks not yet compressed, and the compression policy leaves
    /// the last seven days uncompressed. Without it, an ID that matches
    /// nothing decompresses every compressed chunk of the project.
    pub async fn find_event_by_sdk_id(
        &self,
        project_id: i32,
        sdk_event_id: &str,
    ) -> Result<ErrorEventDomain, ErrorTrackingError> {
        let normalized = normalize_sdk_event_id(sdk_event_id).ok_or_else(|| {
            ErrorTrackingError::Validation(format!(
                "'{}' is not an SDK event ID: expected 32 hexadecimal digits",
                sdk_event_id.chars().take(64).collect::<String>()
            ))
        })?;
        // SDKs send the ID as they hold it; match the forms they use.
        let dashed = format!(
            "{}-{}-{}-{}-{}",
            &normalized[..8],
            &normalized[8..12],
            &normalized[12..16],
            &normalized[16..20],
            &normalized[20..]
        );
        let forms = vec![
            normalized.clone(),
            normalized.to_ascii_uppercase(),
            dashed.clone(),
            dashed.to_ascii_uppercase(),
        ];
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id, timestamp FROM error_events \
                 WHERE project_id = $1 AND (data #>> '{sentry,event_id}') = ANY($2) \
                   AND timestamp >= NOW() - make_interval(days => $3) \
                 ORDER BY timestamp DESC LIMIT 1",
                [
                    project_id.into(),
                    forms.into(),
                    SDK_EVENT_LOOKUP_DAYS.into(),
                ],
            ))
            .await?
            .ok_or(ErrorTrackingError::SdkEventNotFound {
                project_id,
                event_id: normalized,
                searched_days: SDK_EVENT_LOOKUP_DAYS,
            })?;
        let id: i64 = row.try_get("", "id")?;
        let timestamp: chrono::DateTime<chrono::Utc> = row.try_get("", "timestamp")?;
        // The timestamp confines the row read to the chunk the index found.
        let event = error_events::Entity::find_by_id(id)
            .filter(error_events::Column::ProjectId.eq(project_id))
            .filter(error_events::Column::Timestamp.eq(timestamp))
            .one(self.db.as_ref())
            .await?
            .ok_or(ErrorTrackingError::EventNotFound)?;
        Ok(Self::to_domain(event))
    }

    /// Check if project has any error groups
    pub async fn has_error_groups(&self, project_id: i32) -> Result<bool, ErrorTrackingError> {
        let count = error_groups::Entity::find()
            .filter(error_groups::Column::ProjectId.eq(project_id))
            .count(self.db.as_ref())
            .await?;

        Ok(count > 0)
    }
}

/// How far back an SDK event ID is looked up: the events the compression
/// policy leaves uncompressed, which the `error_events_sdk_identity` index
/// covers.
pub const SDK_EVENT_LOOKUP_DAYS: i32 = 7;

/// `sdk_event_id` as 32 lowercase hex digits, or `None` when it is not an
/// event ID (dashes are allowed, as in a UUID).
pub fn normalize_sdk_event_id(sdk_event_id: &str) -> Option<String> {
    let id: String = sdk_event_id
        .trim()
        .chars()
        .filter(|c| *c != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

/// The statuses a group can hold. Anything else would drop the group out of every
/// status filter and stats bucket.
const ERROR_GROUP_STATUSES: [&str; 3] = ["unresolved", "resolved", "ignored"];

pub(crate) fn validate_group_status(status: &str) -> Result<(), ErrorTrackingError> {
    canonical_group_status(status).map(|_| ())
}

/// The known status equal to `status`, as a static string. `assigned` was a
/// status until ADR 111 D1.6 made the assignee a separate field; a write that
/// still sends it means "open", and lands as `unresolved`.
pub(crate) fn canonical_group_status(status: &str) -> Result<&'static str, ErrorTrackingError> {
    if status == "assigned" {
        return Ok("unresolved");
    }
    ERROR_GROUP_STATUSES
        .into_iter()
        .find(|known| *known == status)
        .ok_or_else(|| {
            ErrorTrackingError::Validation(format!(
                "unknown error group status '{status}'; expected one of {}",
                ERROR_GROUP_STATUSES.join(", ")
            ))
        })
}

/// One group a ProGuard mapping renames: the obfuscated type `from` it
/// still carries, and the type `to` the mapping revealed.
pub(crate) struct DeobfuscatedRename {
    pub group_id: i32,
    pub from: String,
    pub to: String,
}

/// Give group `group_id` the exception type `to` that a ProGuard mapping
/// revealed for `from`, and the title that goes with it (`Type: message`).
/// Only a group still named `from` changes, so a group renamed since, or
/// one that took another type, is left alone. True when the group changed.
pub(crate) async fn rename_deobfuscated_group<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
    group_id: i32,
    from: &str,
    to: &str,
) -> Result<bool, sea_orm::DbErr> {
    let rename = DeobfuscatedRename {
        group_id,
        from: from.to_string(),
        to: to.to_string(),
    };
    Ok(rename_deobfuscated_groups(db, project_id, &[rename]).await? > 0)
}

/// [`rename_deobfuscated_group`] for many groups of one project, in one
/// statement. A rename that changes nothing (same type, or an empty one) is
/// skipped. The number of groups changed.
pub(crate) async fn rename_deobfuscated_groups<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
    renames: &[DeobfuscatedRename],
) -> Result<usize, sea_orm::DbErr> {
    let renames: Vec<&DeobfuscatedRename> = renames
        .iter()
        .filter(|rename| rename.from != rename.to && !rename.to.trim().is_empty())
        .collect();
    if renames.is_empty() {
        return Ok(0);
    }
    let ids: Vec<i32> = renames.iter().map(|rename| rename.group_id).collect();
    let from_types: Vec<String> = renames.iter().map(|rename| rename.from.clone()).collect();
    let to_types: Vec<String> = renames.iter().map(|rename| rename.to.clone()).collect();
    let rows = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE error_groups g SET error_type = v.to_type, updated_at = NOW(), \
               title = CASE WHEN left(g.title, char_length(v.from_type)) = v.from_type \
                 THEN v.to_type || substr(g.title, char_length(v.from_type) + 1) \
                 ELSE g.title END \
             FROM unnest($2::int4[], $3::text[], $4::text[]) AS v(id, from_type, to_type) \
             WHERE g.id = v.id AND g.project_id = $1 AND g.error_type = v.from_type \
             RETURNING g.id, v.from_type, v.to_type",
            [
                project_id.into(),
                ids.into(),
                from_types.into(),
                to_types.into(),
            ],
        ))
        .await?;
    for row in &rows {
        let group_id: i32 = row.try_get("", "id")?;
        let from: String = row.try_get("", "from_type")?;
        let to: String = row.try_get("", "to_type")?;
        tracing::info!(
            project_id,
            group_id,
            from,
            to,
            "Error group renamed after its ProGuard mapping was uploaded"
        );
    }
    Ok(rows.len())
}

#[cfg(test)]
mod group_status_tests {
    use super::*;

    #[test]
    fn every_known_status_is_accepted() {
        for status in ERROR_GROUP_STATUSES {
            assert!(validate_group_status(status).is_ok(), "{status}");
        }
    }

    #[test]
    fn an_unknown_status_is_refused_by_name() {
        for status in ["definitely-not-a-status", "", "RESOLVED", " resolved"] {
            let err = validate_group_status(status).unwrap_err();
            assert!(matches!(err, ErrorTrackingError::Validation(_)));
            assert!(err.to_string().contains(&format!("'{status}'")), "{err}");
        }
    }

    #[tokio::test]
    async fn an_unknown_status_is_refused_before_any_query() {
        // An empty mock fails on any query, so a pass proves nothing was read.
        let db = sea_orm::MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let result = ErrorCRUDService::new(Arc::new(db))
            .update_error_group_status(
                1,
                1,
                "definitely-not-a-status".to_string(),
                None,
                crate::services::group_workflow::ReleaseResolution::Plain,
            )
            .await;
        assert!(matches!(result, Err(ErrorTrackingError::Validation(_))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::{error_groups, projects};
    use temps_test_utils::TestDatabase;

    /// Test: Manual error resolution workflow
    ///
    /// Tests that verify the manual resolution functionality:
    ///
    /// 1. Mark error group as "resolved"
    /// 2. Assign error to developer with "assigned" status
    /// 3. Ignore errors with "ignored" status
    /// 4. Proper error handling for non-existent groups
    /// 5. Project isolation - can't update groups from other projects
    async fn create_test_project(db: &Arc<DatabaseConnection>) -> i32 {
        use temps_entities::preset::Preset;
        use uuid::Uuid;

        let unique_slug = format!("test-project-{}", Uuid::new_v4());
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/test".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(unique_slug),
            preset: Set(Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };

        project
            .insert(db.as_ref())
            .await
            .expect("Failed to create project")
            .id
    }

    async fn create_test_error_group(
        db: &Arc<DatabaseConnection>,
        project_id: i32,
        status: &str,
    ) -> i32 {
        let group = error_groups::ActiveModel {
            title: Set("Test Error".to_string()),
            error_type: Set("TypeError".to_string()),
            message_template: Set(Some("Test message".to_string())),
            embedding: Set(None),
            first_seen: Set(Utc::now()),
            last_seen: Set(Utc::now()),
            total_count: Set(1),
            status: Set(status.to_string()),
            assigned_to: Set(None),
            project_id: Set(project_id),
            environment_id: Set(None),
            deployment_id: Set(None),
            visitor_id: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };

        group
            .insert(db.as_ref())
            .await
            .expect("Failed to create error group")
            .id
    }

    #[tokio::test]
    async fn test_global_errors_pagination_and_access() {
        use sea_orm::ConnectionTrait;
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping global errors database test: {error}");
                return;
            }
            Err(error) => panic!("Global errors test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());
        let a = create_test_project(&db).await;
        let b = create_test_project(&db).await;
        let first = create_test_error_group(&db, a, "unresolved").await;
        let second = create_test_error_group(&db, b, "unresolved").await;
        let start = Utc::now() - chrono::Duration::hours(1);
        for (group, project) in [(first, a), (second, b)] {
            db.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
                "INSERT INTO error_events (error_group_id, project_id, timestamp, fingerprint_hash, exception_type, source) VALUES ($1, $2, NOW(), $3, 'TypeError', 'test')",
                vec![group.into(), project.into(), format!("group-{group}").into()],
            )).await.expect("insert error event");
        }
        let end = Utc::now() + chrono::Duration::seconds(1);
        let (page1, total) = service
            .list_global_error_groups(None, &[], 1, 1, None, None, start, end)
            .await
            .expect("global first page");
        let (page2, total2) = service
            .list_global_error_groups(None, &[], 2, 1, None, None, start, end)
            .await
            .expect("global second page");
        assert_eq!((total, total2), (2, 2));
        assert_ne!(page1[0].project_id, page2[0].project_id);
        assert_eq!(page1[0].events_in_range, 1);
        let (visible, count) = service
            .list_global_error_groups(None, &[b], 1, 20, None, None, start, end)
            .await
            .expect("hidden projects");
        assert_eq!(count, 1);
        assert_eq!(visible[0].project_id, a);
        let (scoped, count) = service
            .list_global_error_groups(Some(b), &[], 1, 20, None, None, start, end)
            .await
            .expect("token scope");
        assert_eq!(count, 1);
        assert_eq!(scoped[0].project_id, b);
        let (filtered, count) = service
            .list_global_error_groups(None, &[], 1, 20, Some("resolved"), None, start, end)
            .await
            .expect("status filter");
        assert_eq!(count, 0);
        assert!(filtered.is_empty());
        let (_, count) = service
            .list_global_error_groups(
                None,
                &[],
                1,
                20,
                None,
                Some("no-matching-issue"),
                start,
                end,
            )
            .await
            .expect("global search");
        assert_eq!(count, 0);
    }

    #[test]
    fn assigned_is_no_longer_a_status_and_lands_as_unresolved() {
        assert_eq!(ERROR_GROUP_STATUSES, ["unresolved", "resolved", "ignored"]);
        assert_eq!(canonical_group_status("assigned").ok(), Some("unresolved"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_update_error_group_status_to_resolved() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());

        let project_id = create_test_project(&db).await;
        let group_id = create_test_error_group(&db, project_id, "unresolved").await;

        // Update status to resolved
        let result = service
            .update_error_group_status(
                group_id,
                project_id,
                "resolved".to_string(),
                None,
                crate::services::group_workflow::ReleaseResolution::Plain,
            )
            .await;

        assert!(result.is_ok());

        // Verify status was updated
        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .expect("Failed to fetch group")
            .expect("Group not found");

        assert_eq!(group.status, "resolved");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_legacy_assigned_status_write_keeps_the_group_open() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());

        let project_id = create_test_project(&db).await;
        let group_id = create_test_error_group(&db, project_id, "resolved").await;

        service
            .update_error_group_status(
                group_id,
                project_id,
                "assigned".to_string(),
                None,
                crate::services::group_workflow::ReleaseResolution::Plain,
            )
            .await
            .expect("an old client's 'assigned' is accepted");

        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .expect("Failed to fetch group")
            .expect("Group not found");
        assert_eq!(group.status, "unresolved");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_update_error_group_to_ignored() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());

        let project_id = create_test_project(&db).await;
        let group_id = create_test_error_group(&db, project_id, "unresolved").await;

        // Ignore error
        let result = service
            .update_error_group_status(
                group_id,
                project_id,
                "ignored".to_string(),
                None,
                crate::services::group_workflow::ReleaseResolution::Plain,
            )
            .await;

        assert!(result.is_ok());

        // Verify status
        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .expect("Failed to fetch group")
            .expect("Group not found");

        assert_eq!(group.status, "ignored");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_update_error_group_not_found() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db);

        // Try to update non-existent group
        let result = service
            .update_error_group_status(
                99999,
                1,
                "resolved".to_string(),
                None,
                crate::services::group_workflow::ReleaseResolution::Plain,
            )
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ErrorTrackingError::GroupNotFound
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_update_error_group_wrong_project() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());

        let project_id = create_test_project(&db).await;
        let group_id = create_test_error_group(&db, project_id, "unresolved").await;

        // Try to update from wrong project
        let result = service
            .update_error_group_status(
                group_id,
                99999,
                "resolved".to_string(),
                None,
                crate::services::group_workflow::ReleaseResolution::Plain,
            )
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ErrorTrackingError::GroupNotFound
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_list_error_groups_with_pagination() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());

        let project_id = create_test_project(&db).await;

        // Create multiple error groups
        for _i in 0..5 {
            create_test_error_group(&db, project_id, "unresolved").await;
        }

        // Test pagination
        let (groups, total) = service
            .list_error_groups(
                project_id,
                Some(1),
                Some(3),
                None,
                None,
                None,
                None,
                None,
                None,
                &Default::default(),
            )
            .await
            .expect("Failed to list groups");

        assert_eq!(groups.len(), 3);
        assert_eq!(total, 5);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_list_error_groups_with_status_filter() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());

        let project_id = create_test_project(&db).await;

        // Create groups with different statuses
        create_test_error_group(&db, project_id, "unresolved").await;
        create_test_error_group(&db, project_id, "unresolved").await;
        create_test_error_group(&db, project_id, "resolved").await;

        // Filter by unresolved
        let (groups, total) = service
            .list_error_groups(
                project_id,
                Some(1),
                Some(10),
                Some("unresolved".to_string()),
                None,
                None,
                None,
                None,
                None,
                &Default::default(),
            )
            .await
            .expect("Failed to list groups");

        assert_eq!(groups.len(), 2);
        assert_eq!(total, 2);
        assert!(groups.iter().all(|g| g.status == "unresolved"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_range_event_sort_uses_displayed_counts_before_pagination() {
        use sea_orm::ConnectionTrait;

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping range sort database test: {error}");
                return;
            }
            Err(error) => panic!("Range sort test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());
        let project_id = create_test_project(&db).await;
        let high_all_time = create_test_error_group(&db, project_id, "unresolved").await;
        let high_in_range = create_test_error_group(&db, project_id, "unresolved").await;
        let mut group: error_groups::ActiveModel = error_groups::Entity::find_by_id(high_all_time)
            .one(db.as_ref())
            .await
            .expect("read group")
            .expect("group exists")
            .into();
        group.total_count = Set(100);
        group
            .update(db.as_ref())
            .await
            .expect("update all-time count");

        let start = Utc::now() - chrono::Duration::hours(1);
        for (group_id, count) in [(high_all_time, 1), (high_in_range, 3)] {
            for index in 0..count {
                db.execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "INSERT INTO error_events (error_group_id, project_id, timestamp, fingerprint_hash, exception_type, source) VALUES ($1, $2, NOW(), $3, 'TypeError', 'test')",
                    vec![group_id.into(), project_id.into(), format!("range-{group_id}-{index}").into()],
                ))
                .await
                .expect("insert event");
            }
        }
        let end = Utc::now() + chrono::Duration::seconds(1);

        for (direction, expected_ids) in [
            ("desc", [high_in_range, high_all_time]),
            ("asc", [high_all_time, high_in_range]),
        ] {
            for (index, expected_id) in expected_ids.into_iter().enumerate() {
                let (groups, total) = service
                    .list_error_groups(
                        project_id,
                        Some(index as u64 + 1),
                        Some(1),
                        Some("unresolved".to_string()),
                        None,
                        Some("events_in_range".to_string()),
                        Some(direction.to_string()),
                        Some(start),
                        Some(end),
                        &Default::default(),
                    )
                    .await
                    .expect("range-sorted group page");
                assert_eq!(total, 2);
                assert_eq!(groups.len(), 1);
                assert_eq!(groups[0].id, expected_id);
                assert_eq!(
                    groups[0].events_in_range,
                    Some(if expected_id == high_in_range { 3 } else { 1 })
                );
            }
        }
    }

    /// The busiest groups in the range do not match the filters: the page
    /// must still hold the matching group, not come back empty while the
    /// total says there is one.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_range_event_sort_pages_only_groups_matching_every_filter() {
        use sea_orm::ConnectionTrait;

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping filtered range sort database test: {error}");
                return;
            }
            Err(error) => panic!("Filtered range sort test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());
        let project_id = create_test_project(&db).await;
        let busy = create_test_error_group(&db, project_id, "unresolved").await;
        let quiet = create_test_error_group(&db, project_id, "unresolved").await;
        let mut group: error_groups::ActiveModel = error_groups::Entity::find_by_id(quiet)
            .one(db.as_ref())
            .await
            .expect("read group")
            .expect("group exists")
            .into();
        group.issue_type = Set("performance".to_string());
        group.title = Set("N+1 query in checkout".to_string());
        group.update(db.as_ref()).await.expect("mark performance");

        let start = Utc::now() - chrono::Duration::hours(1);
        for (group_id, count) in [(busy, 5), (quiet, 1)] {
            for index in 0..count {
                db.execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "INSERT INTO error_events (error_group_id, project_id, timestamp, fingerprint_hash, exception_type, source) VALUES ($1, $2, NOW(), $3, 'TypeError', 'test')",
                    vec![group_id.into(), project_id.into(), format!("filtered-{group_id}-{index}").into()],
                ))
                .await
                .expect("insert event");
            }
        }
        let end = Utc::now() + chrono::Duration::seconds(1);

        for refine in [
            crate::services::types::GroupListRefinement {
                issue_type: Some("performance".to_string()),
                ..Default::default()
            },
            crate::services::types::GroupListRefinement {
                search: Some("checkout".to_string()),
                ..Default::default()
            },
        ] {
            let (groups, total) = service
                .list_error_groups(
                    project_id,
                    Some(1),
                    Some(1),
                    None,
                    None,
                    Some("events_in_range".to_string()),
                    Some("desc".to_string()),
                    Some(start),
                    Some(end),
                    &refine,
                )
                .await
                .expect("filtered range-sorted page");
            assert_eq!(total, 1, "{refine:?}");
            assert_eq!(
                groups.iter().map(|g| g.id).collect::<Vec<_>>(),
                vec![quiet],
                "{refine:?}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_get_error_group_by_id() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());

        let project_id = create_test_project(&db).await;
        let group_id = create_test_error_group(&db, project_id, "unresolved").await;

        let group = service
            .get_error_group(group_id, project_id)
            .await
            .expect("Failed to get group");

        assert_eq!(group.id, group_id);
        assert_eq!(group.project_id, project_id);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_has_error_groups() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorCRUDService::new(db.clone());

        let project_id = create_test_project(&db).await;

        // Initially no groups
        let has_groups = service
            .has_error_groups(project_id)
            .await
            .expect("Failed to check groups");
        assert!(!has_groups);

        // Create a group
        create_test_error_group(&db, project_id, "unresolved").await;

        // Now has groups
        let has_groups = service
            .has_error_groups(project_id)
            .await
            .expect("Failed to check groups");
        assert!(has_groups);
    }
}

/// One issue in the instance ledger, with identity resolved in the same query.
#[derive(Debug, FromQueryResult)]
pub struct GlobalErrorGroup {
    pub id: i32,
    pub title: String,
    pub error_type: String,
    pub status: String,
    pub assigned_to: Option<String>,
    pub project_id: i32,
    pub project_name: String,
    pub project_slug: String,
    pub environment_name: Option<String>,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub total_count: i64,
    pub events_in_range: i64,
    pub affected_users: i64,
}

impl ErrorCRUDService {
    /// Control-plane query: pagination and access filtering happen before fetching rows.
    /// Event aggregates cover only the returned page and a bounded time window.
    #[allow(clippy::too_many_arguments)]
    pub async fn list_global_error_groups(
        &self,
        project_id: Option<i32>,
        hidden_projects: &[i32],
        page: u64,
        page_size: u64,
        status: Option<&str>,
        search: Option<&str>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<(Vec<GlobalErrorGroup>, u64), ErrorTrackingError> {
        use sea_orm::ConnectionTrait;
        let (filter, mut values) =
            global_error_filter(project_id, hidden_projects, status, search, start, end);
        let count_sql = format!("SELECT COUNT(*) AS total FROM error_groups g JOIN projects p ON p.id = g.project_id WHERE {filter}");
        let count = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                count_sql,
                values.clone(),
            ))
            .await?
            .ok_or_else(|| {
                ErrorTrackingError::Validation("Global error count returned no result".into())
            })?;
        let total: i64 = count.try_get("", "total")?;
        values.push(page_size.into());
        let limit = values.len();
        values.push(temps_core::config::page_offset(page, page_size).into());
        let offset = values.len();
        let sql = format!(
            r#"
            WITH page AS (
                SELECT g.*, p.name AS project_name, p.slug AS project_slug
                FROM error_groups g JOIN projects p ON p.id = g.project_id
                WHERE {filter}
                ORDER BY g.last_seen DESC, g.id DESC LIMIT ${limit} OFFSET ${offset}
            )
            SELECT g.id, g.title, g.error_type, g.status, g.assigned_to, g.project_id,
                   g.project_name, g.project_slug, env.name AS environment_name,
                   g.first_seen, g.last_seen, g.total_count::bigint AS total_count,
                   counts.events_in_range, counts.affected_users
            FROM page g
            LEFT JOIN environments env ON env.id = g.environment_id AND env.project_id = g.project_id
            CROSS JOIN LATERAL (
                SELECT COUNT(*) AS events_in_range, COUNT(DISTINCT e.visitor_id) AS affected_users
                FROM error_events e WHERE e.error_group_id = g.id AND e.project_id = g.project_id
                AND e.timestamp >= $1 AND e.timestamp <= $2
            ) counts
            ORDER BY g.last_seen DESC, g.id DESC
        "#
        );
        let rows = GlobalErrorGroup::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            values,
        ))
        .all(self.db.as_ref())
        .await?;
        Ok((rows, total as u64))
    }
}

fn global_error_filter(
    project_id: Option<i32>,
    hidden_projects: &[i32],
    status: Option<&str>,
    search: Option<&str>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> (String, Vec<sea_orm::Value>) {
    let mut values: Vec<sea_orm::Value> = vec![start.into(), end.into()];
    let mut conditions = vec!["p.is_deleted = FALSE AND g.merged_into_group_id IS NULL AND EXISTS (SELECT 1 FROM error_events e WHERE e.error_group_id = g.id AND e.project_id = g.project_id AND e.timestamp >= $1 AND e.timestamp <= $2)".to_string()];
    if let Some(id) = project_id {
        values.push(id.into());
        conditions.push(format!("g.project_id = ${}", values.len()));
    }
    // One array parameter, never one parameter or request per hidden project.
    if !hidden_projects.is_empty() {
        values.push(hidden_projects.to_vec().into());
        conditions.push(format!("NOT (g.project_id = ANY(${}))", values.len()));
    }
    if let Some(status) = status {
        values.push(status.to_string().into());
        conditions.push(format!("g.status = ${}", values.len()));
    }
    if let Some(search) = search.filter(|s| !s.trim().is_empty()) {
        values.push(
            format!(
                "%{}%",
                search
                    .trim()
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
            .into(),
        );
        let index = values.len();
        conditions.push(format!("(g.title ILIKE ${index} OR g.error_type ILIKE ${index} OR p.name ILIKE ${index} OR p.slug ILIKE ${index})"));
    }
    (conditions.join(" AND "), values)
}

#[cfg(test)]
mod global_error_tests {
    use super::*;

    #[tokio::test]
    async fn global_errors_postgres_pagination_and_scope() {
        use sea_orm::{ConnectOptions, ConnectionTrait, Database};
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("Skipping PostgreSQL integration: TEST_DATABASE_URL is not configured");
            return;
        };
        let mut options = ConnectOptions::new(url);
        options.max_connections(1).min_connections(1);
        let db = Arc::new(Database::connect(options).await.unwrap());
        db.execute_unprepared(r#"
            CREATE TEMP TABLE projects(id int, name text, slug text, is_deleted bool DEFAULT false);
            CREATE TEMP TABLE environments(id int, project_id int, name text);
            CREATE TEMP TABLE error_groups(id int, title text, error_type text, status text, assigned_to text,
                project_id int, environment_id int, first_seen timestamptz, last_seen timestamptz, total_count bigint);
            CREATE TEMP TABLE error_events(error_group_id int, project_id int, timestamp timestamptz, visitor_id int);
            INSERT INTO projects SELECT i, 'Project '||i, 'project-'||i, false FROM generate_series(1,105) i;
            INSERT INTO environments VALUES(1,1,'production');
            INSERT INTO error_groups SELECT i, 'Failure '||i, 'RuntimeError', 'unresolved', NULL,
                i, 1, '2026-01-01T01:00:00Z', '2026-01-01T01:00:00Z'::timestamptz+i*interval '1 minute', 1
                FROM generate_series(1,105) i;
            INSERT INTO error_events SELECT i,i,'2026-01-01T01:00:00Z',i FROM generate_series(1,105) i;
            INSERT INTO error_events VALUES(104,105,'2026-01-01T01:00:00Z',999);
        "#).await.unwrap();
        let service = ErrorCRUDService::new(db);
        let start = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let end = start + chrono::Duration::days(1);
        let (rows, total) = service
            .list_global_error_groups(None, &[105], 1, 2, None, None, start, end)
            .await
            .unwrap();
        assert_eq!(total, 104);
        assert_eq!(
            rows.iter().map(|row| row.project_id).collect::<Vec<_>>(),
            vec![104, 103]
        );
        assert_eq!(
            rows[0].events_in_range, 1,
            "cross-project events must not contaminate counts"
        );
        assert!(
            rows[0].environment_name.is_none(),
            "cross-project environment must not leak"
        );
        let (rows, total) = service
            .list_global_error_groups(None, &[105], 52, 2, None, None, start, end)
            .await
            .unwrap();
        assert_eq!(total, 104);
        assert_eq!(
            rows.iter().map(|row| row.project_id).collect::<Vec<_>>(),
            vec![2, 1]
        );
        let (rows, total) = service
            .list_global_error_groups(
                Some(1),
                &[],
                1,
                20,
                Some("unresolved"),
                Some("project-1"),
                start,
                end,
            )
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows[0].environment_name.as_deref(), Some("production"));
        let (rows, total) = service
            .list_global_error_groups(Some(105), &[105], 1, 20, None, None, start, end)
            .await
            .unwrap();
        assert_eq!(total, 0);
        assert!(rows.is_empty());
    }

    #[test]
    fn scope_and_hidden_projects_apply_before_pagination() {
        let (sql, values) = global_error_filter(
            Some(7),
            &[8, 9],
            Some("unresolved"),
            Some("50%_off"),
            Utc::now(),
            Utc::now(),
        );
        assert!(sql.contains("g.project_id = $3"));
        assert!(sql.contains("NOT (g.project_id = ANY($4))"));
        assert!(sql.contains("g.status = $5"));
        assert!(sql.contains("p.slug ILIKE $6"));
        assert_eq!(values.len(), 6);
        assert_eq!(values[5], sea_orm::Value::from("%50\\%\\_off%"));
        assert!(sql.contains("e.project_id = g.project_id"));
        assert!(sql.contains("e.timestamp >= $1 AND e.timestamp <= $2"));
    }
}
