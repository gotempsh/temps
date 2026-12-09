// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use std::sync::Arc;
use temps_core::UtcDateTime;
use temps_entities::{environments, error_groups, projects};
use tokio::sync::OnceCell;

use super::error_alert_service::{AlertDelivery, AlertNotification, ErrorAlertService};
use super::error_analytics_service::{ErrorAnalyticsService, ErrorDashboardStats};
use super::error_crud_service::ErrorCRUDService;
use super::error_ingestion_service::ErrorIngestionService;
use super::group_workflow::{
    BulkGroupAction, BulkGroupOutcome, BulkGroupSelector, GroupWorkflowService, IgnoreConditions,
};
use super::source_map_service::SourceMapService;
use super::types::*;

mod ingest;

/// Callback for handing an alert to another subsystem (autopilot).
pub type NotificationCallback =
    Arc<dyn Fn(AlertNotification) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// Callback that sends an alert's notification and says whether it was sent.
pub type AlertDeliveryCallback = Arc<
    dyn Fn(AlertNotification) -> futures::future::BoxFuture<'static, AlertDelivery> + Send + Sync,
>;

/// The reason a fire was not sent when this server has no notification
/// system to send it through.
const NO_NOTIFIER: &str = "Notifications are not available on this server";

/// Facade service that coordinates all error tracking functionality
///
/// This is the main service that applications should use. It delegates
/// to specialized services for different concerns:
/// - Ingestion: Processing and fingerprinting errors
/// - CRUD: Reading and updating error data
/// - Analytics: Statistics and metrics
/// - Source maps: Symbolicating minified stack traces
/// - Alerts: Evaluating alert rules and triggering notifications
pub struct ErrorTrackingService {
    db: Arc<DatabaseConnection>,
    pub ingestion: ErrorIngestionService,
    pub crud: ErrorCRUDService,
    pub analytics: ErrorAnalyticsService,
    pub alerts: ErrorAlertService,
    pub feedback: super::feedback_service::FeedbackService,
    pub client_outcomes: super::client_outcome_service::ClientOutcomeService,
    pub releases: super::release_service::ReleaseService,
    /// Crash-free sessions and users per release (ADR 111, D3).
    pub release_health: Arc<super::release_health::ReleaseHealthService>,
    /// Files sent with events and feedback (ADR 111, D4).
    pub attachments: Arc<super::attachments::AttachmentService>,
    /// Issues, suspect commits and ownership rules (ADR 111, D5).
    pub source_control: Arc<super::source_control::SourceControlService>,
    pub workflow: GroupWorkflowService,
    /// Inbound filter rules (ADR 111, D1.4).
    pub inbound_filters: super::inbound_filters::InboundFilterService,
    inbound_filter_registry: Arc<super::inbound_filters::InboundFilterRegistry>,
    source_map_service: OnceCell<Arc<SourceMapService>>,
    notification_callback: OnceCell<AlertDeliveryCallback>,
    autopilot_callback: OnceCell<NotificationCallback>,
    job_queue: OnceCell<Arc<dyn temps_core::JobQueue>>,
    /// Sends the email that tells a user a group was assigned to them
    /// (ADR 111, D1.6). Unset, assignments are not mailed.
    assignment_mailer: OnceCell<Arc<dyn temps_core::notifications::NotificationService>>,
    /// Decides which assignees may be mailed: the email names the group and
    /// links it, so only users who can open the project receive it. Unset
    /// when no access control is installed, in which case every assignee can.
    project_access: OnceCell<Arc<dyn temps_core::ProjectAccessChecker>>,
    /// Issues alert rules ask for (ADR 111, D5), queued for a worker.
    issue_automation: super::source_control::automation::IssueAutomation,
    issue_automation_worker:
        std::sync::Mutex<Option<super::source_control::automation::IssueAutomationWorker>>,
}

impl ErrorTrackingService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        let inbound_filter_registry =
            Arc::new(super::inbound_filters::InboundFilterRegistry::new());
        let ownership = Arc::new(super::source_control::ownership::OwnershipService::new(
            db.clone(),
        ));
        let source_control = Arc::new(super::source_control::SourceControlService::new(
            db.clone(),
            ownership.clone(),
        ));
        let (issue_automation, issue_queue) =
            super::source_control::automation::IssueAutomation::new(
                super::source_control::automation::AUTO_ISSUE_QUEUE,
            );
        let issue_automation_worker = super::source_control::automation::IssueAutomationWorker::new(
            issue_queue,
            source_control.clone(),
            db.clone(),
            issue_automation.stats(),
        );
        Self {
            db: db.clone(),
            ingestion: ErrorIngestionService::new(db.clone()).with_ownership(ownership.clone()),
            crud: ErrorCRUDService::new(db.clone()),
            analytics: ErrorAnalyticsService::new(db.clone()),
            feedback: super::feedback_service::FeedbackService::new(db.clone()),
            client_outcomes: super::client_outcome_service::ClientOutcomeService::new(db.clone()),
            releases: super::release_service::ReleaseService::new(db.clone()),
            release_health: Arc::new(super::release_health::ReleaseHealthService::new(db.clone())),
            attachments: Arc::new(super::attachments::AttachmentService::new(db.clone())),
            source_control,
            workflow: GroupWorkflowService::new(db.clone()),
            inbound_filters: super::inbound_filters::InboundFilterService::new(
                db.clone(),
                inbound_filter_registry.clone(),
            ),
            inbound_filter_registry,
            alerts: ErrorAlertService::new(db),
            source_map_service: OnceCell::new(),
            notification_callback: OnceCell::new(),
            autopilot_callback: OnceCell::new(),
            job_queue: OnceCell::new(),
            assignment_mailer: OnceCell::new(),
            project_access: OnceCell::new(),
            issue_automation,
            issue_automation_worker: std::sync::Mutex::new(Some(issue_automation_worker)),
        }
    }

    /// Set the source map service for symbolication support.
    /// This is called after construction since SourceMapService and ErrorTrackingService
    /// are created independently in the plugin registration.
    pub fn set_source_map_service(&self, service: Arc<SourceMapService>) {
        let _ = self.source_map_service.set(service);
    }

    /// Set a callback for sending alert notifications.
    /// This is called during plugin initialization to wire up with NotificationService.
    pub fn set_notification_callback(&self, callback: AlertDeliveryCallback) {
        let _ = self.notification_callback.set(callback);
    }

    /// Set a callback for autopilot triggers.
    /// This is called during plugin initialization to wire up with the autopilot job queue.
    /// Only notifications with trigger_type "new_issue" or "regression" are forwarded.
    pub fn set_autopilot_callback(&self, callback: NotificationCallback) {
        let _ = self.autopilot_callback.set(callback);
    }

    /// The attachments of an error event of `group_id` (ADR 111, D4). An
    /// event that is not in the group or project is not found.
    pub async fn list_event_attachments(
        &self,
        project_id: i32,
        group_id: i32,
        event_id: i64,
    ) -> Result<Vec<super::attachments::AttachmentView>, ErrorTrackingError> {
        self.crud
            .get_error_event_by_ids(event_id, group_id, project_id)
            .await?;
        self.attachments
            .list(
                project_id,
                super::attachments::AttachmentOwner::Error(event_id),
            )
            .await
    }

    /// The attachments of a feedback, such as its screenshot (ADR 111, D4).
    pub async fn list_feedback_attachments(
        &self,
        project_id: i32,
        feedback_id: i64,
    ) -> Result<Vec<super::attachments::AttachmentView>, ErrorTrackingError> {
        self.feedback.get(project_id, feedback_id).await?;
        self.attachments
            .list(
                project_id,
                super::attachments::AttachmentOwner::Feedback(feedback_id),
            )
            .await
    }

    /// Delete a feedback and its attachments (ADR 111, D4). A failure to
    /// delete the attachments never fails the delete: the sweeper removes
    /// those of a feedback that is gone.
    pub async fn delete_feedback(
        &self,
        project_id: i32,
        feedback_id: i64,
    ) -> Result<(), ErrorTrackingError> {
        self.feedback.delete(project_id, feedback_id).await?;
        if let Err(error) = self
            .attachments
            .delete_owner(
                project_id,
                super::attachments::AttachmentOwner::Feedback(feedback_id),
            )
            .await
        {
            tracing::warn!(
                project_id,
                feedback_id,
                "could not delete the attachments of feedback {feedback_id} in project {project_id}, leaving them to the sweeper: {error}"
            );
        }
        Ok(())
    }

    /// Mail assignees through this service (ADR 111, D1.6).
    pub fn set_assignment_mailer(
        &self,
        mailer: Arc<dyn temps_core::notifications::NotificationService>,
    ) {
        let _ = self.assignment_mailer.set(mailer);
    }

    /// Check project access before mailing an assignee (ADR 111, D1.6).
    pub fn set_project_access_checker(&self, checker: Arc<dyn temps_core::ProjectAccessChecker>) {
        let _ = self.project_access.set(checker);
    }

    /// Assign a group to a user or team, or unassign it (ADR 111, D1.6).
    ///
    /// The status is untouched. A new assignee triggers the `status_change`
    /// alert rules that list `assigned` (the status assignment used to be),
    /// and is mailed in the background when an email provider is set up; a
    /// failed or missing mail never fails the assignment. `base_url` is the
    /// console origin, used to link the group's page in the email.
    pub async fn assign_error_group(
        &self,
        project_id: i32,
        group_id: i32,
        assignee: Option<super::group_workflow::Assignee>,
        assigned_by: Option<String>,
        base_url: Option<String>,
    ) -> Result<super::group_workflow::AssignmentOutcome, ErrorTrackingError> {
        let outcome = self
            .workflow
            .set_assignee(project_id, group_id, assignee)
            .await?;
        let changed = outcome.previous != assignee;
        if changed && assignee.is_some() {
            if let Some(group) = self.load_group(group_id).await {
                let notifications = self.alerts.evaluate_status_change(&group, "assigned").await;
                let enriched = self.enrich_notifications(notifications, project_id).await;
                self.send_alert_notifications(enriched).await;
            }
        }
        if let Some(mailer) = self.assignment_mailer.get() {
            if outcome.recipients.is_empty() {
                return Ok(outcome);
            }
            let mailer = mailer.clone();
            let checker = self.project_access.get().cloned();
            let slug = temps_entities::projects::Entity::find_by_id(project_id)
                .one(self.db.as_ref())
                .await?
                .map(|project| project.slug);
            let console_url = match (base_url, slug) {
                (Some(base), Some(slug)) => Some(format!(
                    "{}/projects/{slug}/errors/{group_id}",
                    base.trim_end_matches('/')
                )),
                _ => None,
            };
            let outcome = outcome.clone();
            // The access check and the mail run after the assignment has
            // answered: neither may slow it down or fail it.
            tokio::spawn(async move {
                let to = recipients_with_access(
                    checker.as_deref(),
                    project_id,
                    group_id,
                    &outcome.recipients,
                )
                .await;
                if to.is_empty() {
                    return;
                }
                let message = assignment_email(&outcome, to, group_id, assigned_by, console_url);
                match mailer.is_email_provider_configured().await {
                    Ok(true) => {
                        if let Err(error) = mailer.send_transactional_email(message).await {
                            tracing::warn!(
                                project_id,
                                group_id,
                                "failed to mail the assignee of error group {group_id}: {error}"
                            );
                        }
                    }
                    Ok(false) => tracing::debug!(
                        project_id,
                        group_id,
                        "no email provider; assignment of error group {group_id} not mailed"
                    ),
                    Err(error) => tracing::warn!(
                        project_id,
                        group_id,
                        "could not check the email provider for error group {group_id}: {error}"
                    ),
                }
            });
        }
        Ok(outcome)
    }

    /// Announce new and regressed groups on the job queue (ADR-054), so
    /// autofix can act on them without depending on an alert rule.
    pub fn set_job_queue(&self, queue: Arc<dyn temps_core::JobQueue>) {
        let _ = self.job_queue.set(queue);
    }

    /// Publish [`temps_core::ErrorGroupOpenedJob`]. Only new groups and
    /// regressions reach here, so ingest pays this once per issue, not per
    /// event; a failed send is logged and never fails the ingest.
    async fn announce_group_opened(&self, group: &error_groups::Model, regression: bool) {
        let Some(queue) = self.job_queue.get() else {
            return;
        };
        let job = temps_core::Job::ErrorGroupOpened(temps_core::ErrorGroupOpenedJob {
            project_id: group.project_id,
            error_group_id: group.id,
            environment_id: group.environment_id,
            regression,
        });
        if let Err(error) = queue.send(job).await {
            tracing::warn!(
                project_id = group.project_id,
                error_group_id = group.id,
                "failed to announce error group {} of project {}: {}",
                group.id,
                group.project_id,
                error
            );
        }
    }

    /// The worker that opens the issues alert rules ask for; taken once,
    /// by the plugin, which runs it.
    pub fn take_issue_automation_worker(
        &self,
    ) -> Option<super::source_control::automation::IssueAutomationWorker> {
        self.issue_automation_worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// What the issue automation did since the server started.
    pub fn issue_automation_stats(
        &self,
    ) -> Arc<super::source_control::automation::IssueAutomationStats> {
        self.issue_automation.stats()
    }

    /// Queue an issue for every group a rule with `open_issue` fired for,
    /// once per group in this batch. Never waits: a full queue drops.
    fn queue_rule_issues(&self, notifications: &[AlertNotification]) {
        let mut queued: Vec<i32> = Vec::new();
        for notification in notifications.iter().filter(|n| n.open_issue) {
            if queued.contains(&notification.group_id) {
                continue;
            }
            queued.push(notification.group_id);
            self.issue_automation
                .offer(super::source_control::automation::AutoIssueJob {
                    project_id: notification.project_id,
                    group_id: notification.group_id,
                });
        }
    }

    async fn record_delivery(&self, notification: &AlertNotification, delivery: &AlertDelivery) {
        self.alerts
            .record_delivery(
                notification.rule_id,
                notification.group_id,
                notification.fired_at,
                delivery,
            )
            .await;
    }

    /// Send notifications for alert results
    async fn send_alert_notifications(&self, notifications: Vec<AlertNotification>) {
        if notifications.is_empty() {
            tracing::debug!("No alert notifications to send");
            return;
        }
        self.queue_rule_issues(&notifications);
        if let Some(callback) = self.notification_callback.get() {
            tracing::info!("Sending {} alert notification(s)", notifications.len());
            for notification in &notifications {
                tracing::info!(
                    "Firing alert: rule='{}' group='{}' priority='{}'",
                    notification.rule_name,
                    notification.group_title,
                    notification.priority
                );
                let delivery = callback(notification.clone()).await;
                self.record_delivery(notification, &delivery).await;
            }
        } else {
            tracing::warn!(
                "Alert notifications generated ({}) but no notification callback is set",
                notifications.len()
            );
            let delivery = AlertDelivery::not_sent(NO_NOTIFIER);
            for notification in &notifications {
                self.record_delivery(notification, &delivery).await;
            }
        }

        // Fire autopilot callback for new_issue and regression triggers
        if let Some(autopilot_cb) = self.autopilot_callback.get() {
            for notification in &notifications {
                if notification.trigger_type == "new_issue"
                    || notification.trigger_type == "regression"
                {
                    autopilot_cb(notification.clone()).await;
                }
            }
        }
    }

    /// How many stored attachments each of the project's `event_ids` has, in
    /// one query; an event without any is absent.
    pub async fn attachment_counts(
        &self,
        project_id: i32,
        event_ids: &[i64],
    ) -> Result<std::collections::HashMap<i64, u32>, ErrorTrackingError> {
        if event_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows = sea_orm::ConnectionTrait::query_all(
            self.db.as_ref(),
            sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT owner_id, COUNT(*) AS n FROM error_attachments \
                 WHERE project_id = $1 AND owner_kind = 'error' AND owner_id = ANY($2) \
                   AND stored_at IS NOT NULL \
                 GROUP BY owner_id",
                [project_id.into(), event_ids.to_vec().into()],
            ),
        )
        .await?;
        rows.into_iter()
            .map(|row| {
                let id: i64 = row.try_get("", "owner_id")?;
                let n: i64 = row.try_get("", "n")?;
                Ok((id, u32::try_from(n).unwrap_or(u32::MAX)))
            })
            .collect()
    }

    /// The group's short ID, `SLUG-12`; `None` for a group an older binary
    /// inserted. A group of another project is not found.
    pub async fn group_short_id(
        &self,
        project_id: i32,
        group_id: i32,
    ) -> Result<Option<String>, ErrorTrackingError> {
        let row = sea_orm::ConnectionTrait::query_one(
            self.db.as_ref(),
            sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT g.short_id_number, p.slug FROM error_groups g \
                 JOIN projects p ON p.id = g.project_id \
                 WHERE g.id = $1 AND g.project_id = $2",
                [group_id.into(), project_id.into()],
            ),
        )
        .await?
        .ok_or(ErrorTrackingError::GroupNotInProject {
            project_id,
            group_id,
        })?;
        let number: Option<i32> = row.try_get("", "short_id_number")?;
        let slug: String = row.try_get("", "slug")?;
        Ok(number.map(|number| super::group_workflow::short_id::format_short_id(&slug, number)))
    }

    /// Load an error group by ID
    async fn load_group(&self, group_id: i32) -> Option<error_groups::Model> {
        error_groups::Entity::find_by_id(group_id)
            .one(self.db.as_ref())
            .await
            .ok()
            .flatten()
    }

    /// The inbound filter rule that drops this Sentry error event, if any
    /// (ADR 111, D1.4). Called at ingest before anything is stored: an
    /// in-memory lookup with no lock and no database call. The drop is
    /// counted against the rule.
    pub fn inbound_filter_drop(&self, error_data: &CreateErrorEventData) -> Option<i32> {
        self.inbound_filter_registry.evaluate(error_data)
    }

    /// Flush the inbound filters' drop counters and reload the rules if any
    /// changed. Run by the plugin's cleanup loop; failures are logged and
    /// retried on the next tick, and the rules in memory stay in force.
    pub async fn refresh_inbound_filters(&self) {
        if let Err(error) = self.inbound_filter_registry.flush(self.db.as_ref()).await {
            tracing::warn!(
                error = %error,
                "Failed to flush inbound filter drop counts; they are kept for the next attempt"
            );
        }
        if let Err(error) = self
            .inbound_filter_registry
            .refresh_if_changed(self.db.as_ref())
            .await
        {
            tracing::warn!(
                error = %error,
                "Failed to refresh inbound filters; the rules in memory stay in force"
            );
        }
    }

    // Convenience methods that delegate to specialized services

    /// Process a new error event.
    /// If a source map service is configured and the event has a release version,
    /// stack traces will be symbolicated before storage.
    /// After ingestion, evaluates alert rules and sends notifications.
    pub async fn process_error_event(
        &self,
        error_data: CreateErrorEventData,
    ) -> Result<i32, ErrorTrackingError> {
        Ok(self
            .process_error_event_with_receipt(error_data)
            .await?
            .group_id)
    }

    pub async fn cleanup_source_keys(&self) -> Result<u64, ErrorTrackingError> {
        if let Some(source_maps) = self.source_map_service.get() {
            if source_maps.cleanup_artifact_chunks().await.is_err() {
                tracing::warn!(
                    error_class = "artifact_chunk_cleanup",
                    "Expired artifact chunk cleanup failed"
                );
            }
        }
        if temps_otel::storage::receipts::cleanup(self.db.as_ref())
            .await
            .is_err()
        {
            tracing::warn!(
                error_class = "telemetry_receipt_cleanup",
                "Telemetry retry receipt cleanup failed"
            );
        }
        self.ingestion.cleanup_source_keys().await
    }

    /// Write the activity entry for an event that reopened a group. Runs
    /// once per reopening: the reopen is claimed in the ingest transaction
    /// and a retried event is not stored again. A failed write is logged.
    async fn record_regression(
        &self,
        project_id: i32,
        group_id: i32,
        previous_status: &str,
        release: Option<String>,
    ) {
        let release = release
            .filter(|release| !release.is_empty())
            .map(|release| {
                release
                    .chars()
                    .take(super::group_workflow::MAX_RELEASE_CHARS)
                    .collect()
            });
        if let Err(error) = self
            .workflow
            .record_activity(
                project_id,
                &[group_id],
                super::group_workflow::ActivityKind::Regressed,
                None,
                super::group_workflow::ActivityDetails {
                    status: Some(previous_status.to_string()),
                    release,
                    ..Default::default()
                },
            )
            .await
        {
            tracing::error!(
                project_id,
                group_id,
                "Failed to record the regression of an error group: {}",
                error
            );
        }
    }

    /// What the performance scanner last did for a project (ADR 111, D2).
    pub async fn performance_scan_state(
        &self,
        project_id: i32,
    ) -> Result<Option<super::performance::ScanState>, ErrorTrackingError> {
        super::performance::scan_state(self.db.as_ref(), project_id).await
    }

    /// The project's performance detector thresholds.
    pub async fn performance_thresholds(
        &self,
        project_id: i32,
    ) -> Result<super::performance::thresholds::PerformanceThresholds, ErrorTrackingError> {
        super::performance::thresholds::performance_thresholds(self.db.as_ref(), project_id).await
    }

    /// Change the project's performance detector thresholds.
    pub async fn set_performance_thresholds(
        &self,
        project_id: i32,
        thresholds: super::performance::thresholds::PerformanceThresholds,
    ) -> Result<super::performance::thresholds::PerformanceThresholds, ErrorTrackingError> {
        super::performance::thresholds::set_performance_thresholds(
            self.db.as_ref(),
            project_id,
            thresholds,
        )
        .await
    }

    pub async fn process_error_event_with_receipt(
        &self,
        error_data: CreateErrorEventData,
    ) -> Result<super::types::ErrorIngestReceipt, ErrorTrackingError> {
        let (event, facts) = self.prepare_event(error_data).await;
        let outcome = self
            .ingestion
            .process_with_fingerprint(event.data, event.fingerprint, event.previous_fingerprint)
            .await?;
        Ok(self
            .finish_event(
                &facts,
                outcome,
                crate::services::error_alert_service::LaterInBatch::default(),
                &mut ingest::FinishMemo::default(),
            )
            .await)
    }

    /// List error groups (delegates to CRUD service).
    ///
    /// When `start_date` and `end_date` are both provided, the result is restricted to groups
    /// that have at least one event in that window, and each returned group will have
    /// `events_in_range` / `affected_users` populated.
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
        self.crud
            .list_error_groups(
                project_id,
                page,
                page_size,
                status_filter,
                environment_id,
                sort_by,
                sort_order,
                start_date,
                end_date,
                refine,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn list_global_error_groups(
        &self,
        project_id: Option<i32>,
        hidden: &[i32],
        page: u64,
        page_size: u64,
        status: Option<&str>,
        search: Option<&str>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<(Vec<super::error_crud_service::GlobalErrorGroup>, u64), ErrorTrackingError> {
        self.crud
            .list_global_error_groups(
                project_id, hidden, page, page_size, status, search, start, end,
            )
            .await
    }

    /// Get error group by ID (delegates to CRUD service)
    ///
    /// A group whose crashes were obfuscated is renamed here once the
    /// ProGuard mapping they name has been uploaded: its newest event says
    /// what the type really is.
    pub async fn get_error_group(
        &self,
        group_id: i32,
        project_id: i32,
    ) -> Result<ErrorGroupDomain, ErrorTrackingError> {
        let group = self.crud.get_error_group(group_id, project_id).await?;
        if self
            .adopt_newest_event_type(project_id, group_id, Some(&group.error_type))
            .await?
        {
            return self.crud.get_error_group(group_id, project_id).await;
        }
        Ok(group)
    }

    /// Rename a group whose type is still obfuscated to what its newest
    /// event's mapping reveals (see
    /// [`ErrorCRUDService::adopt_deobfuscated_type`]). Always the newest
    /// event, whichever was read: two builds can give one obfuscated type
    /// different original classes, and a group named from an older crash
    /// could not be corrected by the newest, since the rename only applies
    /// to a group still carrying the obfuscated type. `current_type`, when
    /// known, skips the work for a group already renamed. True when renamed.
    async fn adopt_newest_event_type(
        &self,
        project_id: i32,
        group_id: i32,
        current_type: Option<&str>,
    ) -> Result<bool, ErrorTrackingError> {
        let Some(sm_service) = self.source_map_service.get() else {
            return Ok(false);
        };
        let Some((stored_type, data)) = self
            .crud
            .latest_event_type_and_data(group_id, project_id)
            .await?
        else {
            return Ok(false);
        };
        if current_type.is_some_and(|current| current != stored_type) {
            return Ok(false);
        }
        let Some(revealed) = sm_service.proguard_exception_type(project_id, &data).await else {
            return Ok(false);
        };
        self.crud
            .adopt_deobfuscated_type(project_id, group_id, &stored_type, &revealed)
            .await
    }

    /// After a read deobfuscated one of a group's events, rename the group
    /// from its newest event. A failure is logged: the event is still
    /// returned.
    async fn adopt_event_type(&self, project_id: i32, group_id: i32) {
        if let Err(error) = self
            .adopt_newest_event_type(project_id, group_id, None)
            .await
        {
            tracing::warn!(
                project_id,
                group_id,
                "Could not rename error group after deobfuscating its event: {error}"
            );
        }
    }

    /// Update error group status (delegates to CRUD service).
    /// Evaluates status change alert rules after the update.
    pub async fn update_error_group_status(
        &self,
        group_id: i32,
        project_id: i32,
        status: String,
        ignore: Option<IgnoreConditions>,
        resolution: super::group_workflow::ReleaseResolution,
    ) -> Result<Option<String>, ErrorTrackingError> {
        let fix_release = self
            .crud
            .update_error_group_status(group_id, project_id, status.clone(), ignore, resolution)
            .await?;

        // Evaluate status change alert rules
        if let Some(group) = self.load_group(group_id).await {
            let notifications = self.alerts.evaluate_status_change(&group, &status).await;
            let enriched = self.enrich_notifications(notifications, project_id).await;
            self.send_alert_notifications(enriched).await;
        }

        Ok(fix_release)
    }

    /// Change the status of many error groups of one project (ADR 111, D1).
    ///
    /// Delegates the write to the workflow service, then evaluates
    /// `status_change` alert rules for the groups that actually changed. The
    /// alert work is bounded by the project's rule count, and its delivery by
    /// `BULK_STATUS_CHANGE_NOTIFICATION_LIMIT`.
    pub async fn bulk_update_error_group_status(
        &self,
        project_id: i32,
        selector: BulkGroupSelector,
        action: BulkGroupAction,
        ignore: Option<IgnoreConditions>,
        resolution: super::group_workflow::ReleaseResolution,
    ) -> Result<BulkGroupOutcome, ErrorTrackingError> {
        let outcome = self
            .workflow
            .bulk_update_status(project_id, selector, action, ignore, resolution)
            .await?;
        if outcome.updated_ids.is_empty() {
            return Ok(outcome);
        }
        // One read for the page of groups that changed, never one per group.
        let groups = error_groups::Entity::find()
            .filter(error_groups::Column::Id.is_in(outcome.updated_ids.clone()))
            .filter(error_groups::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await
            .unwrap_or_else(|error| {
                tracing::error!(
                    project_id,
                    "Failed to load bulk-updated error groups for alert evaluation: {}",
                    error
                );
                Vec::new()
            });
        let notifications = self
            .alerts
            .evaluate_status_change_many(project_id, &groups, action.target_status())
            .await;
        let enriched = self.enrich_notifications(notifications, project_id).await;
        self.send_alert_notifications(enriched).await;
        Ok(outcome)
    }

    /// List error events (delegates to CRUD service)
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
        let (mut events, total) = self
            .crud
            .list_error_events_filtered(group_id, project_id, page, page_size, filter)
            .await?;
        if let Some(sm_service) = self.source_map_service.get() {
            let mut renamed = false;
            for event in &mut events {
                if let Some(data) = &mut event.data {
                    let stored_type = data.get("exception_type").cloned();
                    sm_service.symbolicate_stored_event(project_id, data).await;
                    let deobfuscated = data.get("exception_type") != stored_type.as_ref();
                    if let Some(frames) = data.get("stack_trace") {
                        event.stack_trace = Some(frames.clone());
                    }
                    if let Some(ty) = data
                        .get("exception_type")
                        .and_then(serde_json::Value::as_str)
                    {
                        // Every event of the page is the group's: once one
                        // reveals a new type, rename the group from its
                        // newest event, at most once per page.
                        if deobfuscated && !renamed && ty != event.exception_type {
                            renamed = true;
                            self.adopt_event_type(project_id, group_id).await;
                        }
                        event.exception_type = ty.to_string();
                    }
                }
            }
        }
        Ok((events, total))
    }

    /// Get error statistics (delegates to analytics service)
    pub async fn get_error_stats(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<ErrorGroupStats, ErrorTrackingError> {
        self.analytics
            .get_error_stats(project_id, environment_id)
            .await
    }

    /// Get error time series (delegates to analytics service).
    ///
    /// `environment_id` is AND-combined with `project_id` in the underlying query so providing
    /// an environment from a different project simply returns zero-filled buckets.
    pub async fn get_error_time_series(
        &self,
        project_id: i32,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        interval: &str,
        environment_id: Option<i32>,
    ) -> Result<Vec<ErrorTimeSeriesPoint>, ErrorTrackingError> {
        self.analytics
            .get_error_time_series(project_id, start_time, end_time, interval, environment_id)
            .await
    }

    /// Get dashboard stats (delegates to analytics service)
    pub async fn get_dashboard_stats(
        &self,
        project_id: i32,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        environment_id: Option<i32>,
        compare_to_previous: bool,
    ) -> Result<ErrorDashboardStats, ErrorTrackingError> {
        self.analytics
            .get_dashboard_stats(
                project_id,
                start_time,
                end_time,
                environment_id,
                compare_to_previous,
            )
            .await
    }

    /// Check if project has error groups (delegates to CRUD service)
    pub async fn has_error_groups(&self, project_id: i32) -> Result<bool, ErrorTrackingError> {
        self.crud.has_error_groups(project_id).await
    }

    /// Get a specific error event by ID (delegates to CRUD service).
    ///
    /// Performs on-the-fly symbolication if:
    /// - A source map service is configured
    /// - The event has Debug ID images or a release version
    /// - The stack frames haven't been symbolicated yet
    pub async fn get_error_event(
        &self,
        event_id: i64,
        group_id: i32,
        project_id: i32,
    ) -> Result<ErrorEventDomain, ErrorTrackingError> {
        let mut event = self
            .crud
            .get_error_event_by_ids(event_id, group_id, project_id)
            .await?;

        // On-the-fly symbolication: resolve stack frames using stored source maps
        if let Some(sm_service) = self.source_map_service.get() {
            if let Some(data) = &mut event.data {
                let stored_type = data.get("exception_type").cloned();
                sm_service.symbolicate_stored_event(project_id, data).await;
                let deobfuscated = data.get("exception_type") != stored_type.as_ref();
                if let Some(frames) = data.get("stack_trace") {
                    event.stack_trace = Some(frames.clone());
                }
                if let Some(ty) = data
                    .get("exception_type")
                    .and_then(serde_json::Value::as_str)
                {
                    if deobfuscated && ty != event.exception_type {
                        self.adopt_event_type(project_id, group_id).await;
                    }
                    event.exception_type = ty.to_string();
                }
            }
        }

        Ok(event)
    }

    /// The event an SDK returned `sdk_event_id` for, symbolicated like
    /// [`Self::get_error_event`], and the group it belongs to.
    pub async fn find_event_by_sdk_id(
        &self,
        project_id: i32,
        sdk_event_id: &str,
    ) -> Result<(ErrorEventDomain, ErrorGroupDomain), ErrorTrackingError> {
        let found = self
            .crud
            .find_event_by_sdk_id(project_id, sdk_event_id)
            .await?;
        let event = self
            .get_error_event(found.id, found.error_group_id, project_id)
            .await?;
        let group = self
            .crud
            .get_error_group(event.error_group_id, project_id)
            .await?;
        Ok((event, group))
    }

    /// Enrich alert notifications with project/environment names for better emails
    async fn enrich_notifications(
        &self,
        notifications: Vec<AlertNotification>,
        project_id: i32,
    ) -> Vec<AlertNotification> {
        if notifications.is_empty() {
            return notifications;
        }

        // Look up project name and slug (slug is used to build deep links in notifications)
        let project = projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await
            .ok()
            .flatten();
        let project_slug = project.as_ref().map(|p| p.slug.clone());
        let project_name = project
            .map(|p| p.name)
            .unwrap_or_else(|| format!("Project {}", project_id));

        // Collect unique environment IDs to resolve
        let env_ids: std::collections::HashSet<i32> = notifications
            .iter()
            .filter_map(|n| n.environment_id)
            .collect();

        // Resolve environment names in batch
        let mut env_names: std::collections::HashMap<i32, String> =
            std::collections::HashMap::new();
        for env_id in env_ids {
            if let Some(name) = self.resolve_environment_name(env_id).await {
                env_names.insert(env_id, name);
            }
        }

        notifications
            .into_iter()
            .map(|mut n| {
                n.project_name = Some(project_name.clone());
                n.project_slug = project_slug.clone();
                if let Some(env_id) = n.environment_id {
                    n.environment_name = env_names.get(&env_id).cloned();
                }
                n
            })
            .collect()
    }

    async fn resolve_environment_name(&self, environment_id: i32) -> Option<String> {
        environments::Entity::find_by_id(environment_id)
            .one(self.db.as_ref())
            .await
            .ok()
            .flatten()
            .map(|e| e.name)
    }
}

/// The emails of the `recipients` who can open `project_id`.
///
/// A team can be assigned to a group of a project only some of its members
/// can access, and the email carries the group's title and link, so the rest
/// are left out. Every member is checked in one batch; if the check fails,
/// nobody is mailed. Without a checker (no access control installed)
/// everyone can access the project.
async fn recipients_with_access(
    checker: Option<&dyn temps_core::ProjectAccessChecker>,
    project_id: i32,
    group_id: i32,
    recipients: &[super::group_workflow::AssignmentRecipient],
) -> Vec<String> {
    let Some(checker) = checker else {
        return recipients.iter().map(|r| r.email.clone()).collect();
    };
    let user_ids: Vec<i32> = recipients.iter().map(|r| r.user_id).collect();
    let access = match checker
        .users_can_access_project(&user_ids, project_id)
        .await
    {
        Ok(access) => access,
        Err(error) => {
            tracing::warn!(
                project_id,
                group_id,
                "could not check which of {} assignees can access project {project_id}, so nobody is mailed about error group {group_id}: {error}",
                user_ids.len()
            );
            return Vec::new();
        }
    };
    recipients
        .iter()
        .filter(|recipient| {
            let allowed = access.get(&recipient.user_id).copied().unwrap_or(false);
            if !allowed {
                tracing::debug!(
                    project_id,
                    group_id,
                    user_id = recipient.user_id,
                    "user {} cannot access project {project_id}; not mailed about error group {group_id}",
                    recipient.user_id
                );
            }
            allowed
        })
        .map(|recipient| recipient.email.clone())
        .collect()
}

/// The email telling an assignee about a group. Plain text plus a link.
fn assignment_email(
    outcome: &super::group_workflow::AssignmentOutcome,
    to: Vec<String>,
    group_id: i32,
    assigned_by: Option<String>,
    console_url: Option<String>,
) -> temps_core::notifications::EmailMessage {
    let to_whom = outcome
        .current
        .as_ref()
        .map(|a| {
            if a.kind == "team" {
                format!("your team {}", a.name)
            } else {
                "you".to_string()
            }
        })
        .unwrap_or_else(|| "you".to_string());
    let by = assigned_by
        .map(|who| format!(" by {who}"))
        .unwrap_or_default();
    let link = console_url
        .map(|url| format!("\n\nOpen it: {url}"))
        .unwrap_or_default();
    temps_core::notifications::EmailMessage {
        to,
        subject: format!(
            "Error #{group_id} assigned to {to_whom}: {}",
            outcome.group_title
        ),
        body: format!(
            "Error group #{group_id} \"{}\" was assigned to {to_whom}{by}.{link}",
            outcome.group_title
        ),
        html_body: None,
        from: None,
        reply_to: None,
    }
}

#[cfg(test)]
mod assignment_mail_tests {
    use super::recipients_with_access;
    use crate::services::group_workflow::AssignmentRecipient;
    use async_trait::async_trait;

    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Grants project 7 to user 1 only. With `failing`, the check fails.
    /// Answers in batches only, and counts them.
    #[derive(Default)]
    struct OneMemberChecker {
        failing: bool,
        single: AtomicUsize,
        batches: AtomicUsize,
    }

    #[async_trait]
    impl temps_core::ProjectAccessChecker for OneMemberChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            self.single.fetch_add(1, Ordering::SeqCst);
            Err("the recipient filter must check users in one batch".into())
        }

        async fn users_can_access_project(
            &self,
            user_ids: &[i32],
            project_id: i32,
        ) -> Result<BTreeMap<i32, bool>, Box<dyn std::error::Error + Send + Sync>> {
            self.batches.fetch_add(1, Ordering::SeqCst);
            if self.failing {
                return Err("access store unavailable".into());
            }
            Ok(user_ids
                .iter()
                .map(|&user_id| (user_id, user_id == 1 && project_id == 7))
                .collect())
        }
    }

    fn team() -> Vec<AssignmentRecipient> {
        (1..=3)
            .map(|user_id| AssignmentRecipient {
                user_id,
                email: format!("member{user_id}@example.test"),
            })
            .collect()
    }

    #[tokio::test]
    async fn only_members_who_can_open_the_project_are_mailed_in_one_batched_check() {
        let checker = OneMemberChecker::default();
        let to = recipients_with_access(Some(&checker), 7, 42, &team()).await;
        assert_eq!(to, vec!["member1@example.test".to_string()]);
        assert_eq!(checker.batches.load(Ordering::SeqCst), 1);
        assert_eq!(checker.single.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_failed_check_mails_nobody() {
        let checker = OneMemberChecker {
            failing: true,
            ..Default::default()
        };
        let to = recipients_with_access(Some(&checker), 7, 42, &team()).await;
        assert!(to.is_empty(), "{to:?}");
    }

    #[tokio::test]
    async fn a_project_none_of_them_can_open_mails_nobody() {
        let checker = OneMemberChecker::default();
        let to = recipients_with_access(Some(&checker), 8, 42, &team()).await;
        assert!(to.is_empty(), "{to:?}");
    }

    #[tokio::test]
    async fn without_access_control_every_member_is_mailed() {
        let to = recipients_with_access(None, 7, 42, &team()).await;
        assert_eq!(to.len(), 3);
    }
}

#[cfg(test)]
mod alert_delivery_tests {
    use super::*;
    use crate::services::error_alert_service::RuleActions;
    use crate::services::group_workflow::tests::{create_group, create_project, GroupSpec};
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    /// A fire is recorded as sent only when its notification was sent; when
    /// it was not, the fire says why.
    #[tokio::test]
    async fn a_fire_records_whether_its_notification_was_sent_and_why_not() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping alert delivery test: {error}");
                return;
            }
            Err(error) => panic!("alert delivery test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let service = ErrorTrackingService::new(db.clone());
        let rule = service
            .alerts
            .create_rule(
                project,
                "Every new issue".into(),
                "new_issue".into(),
                serde_json::json!({}),
                None,
                None,
                "High".into(),
                30,
                true,
                RuleActions::default(),
            )
            .await
            .expect("create rule");
        let fire_for = |name: &'static str| {
            let service = &service;
            let db = db.clone();
            async move {
                let group_id = create_group(
                    db.as_ref(),
                    project,
                    GroupSpec {
                        title: name,
                        ..Default::default()
                    },
                )
                .await;
                let group = temps_entities::error_groups::Entity::find_by_id(group_id)
                    .one(db.as_ref())
                    .await
                    .expect("load")
                    .expect("group");
                let fired = service
                    .alerts
                    .evaluate_new_group(&group, false, Some("error"))
                    .await;
                assert_eq!(fired.len(), 1, "{fired:?}");
                service.send_alert_notifications(fired).await;
            }
        };
        let fires = || async {
            service
                .alerts
                .list_rule_fires(project, rule.id, 1, 10)
                .await
                .expect("fires")
                .fires
        };

        // No notification system on this server.
        fire_for("First failure").await;
        let first = fires().await;
        assert!(!first[0].notification_sent);
        assert_eq!(
            first[0].notification_error.as_deref(),
            Some("Notifications are not available on this server")
        );

        // A notifier that sends, then one that finds no provider.
        let sent = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let answer = sent.clone();
        service.set_notification_callback(Arc::new(move |_| {
            let sent = answer.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if sent {
                    AlertDelivery::Sent
                } else {
                    AlertDelivery::not_sent(
                        "No notification provider is configured for error alerts",
                    )
                }
            })
        }));
        fire_for("Second failure").await;
        let second = fires().await;
        assert!(second[0].notification_sent, "{:?}", second[0]);
        assert_eq!(second[0].notification_error, None);

        sent.store(false, std::sync::atomic::Ordering::SeqCst);
        fire_for("Third failure").await;
        let third = fires().await;
        assert!(!third[0].notification_sent);
        assert_eq!(
            third[0].notification_error.as_deref(),
            Some("No notification provider is configured for error alerts")
        );
    }
}
