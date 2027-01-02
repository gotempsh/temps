// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod acme_accounts;
pub mod acme_orders;
pub mod address_tailnet_principals;
pub mod ai_agent_cli_settings;
pub mod ai_application_git_bindings;
pub mod ai_application_projects;
pub mod ai_application_workspaces;
pub mod ai_applications;
pub mod ai_blueprint_versions;
pub mod ai_blueprints;
pub mod ai_chat_attachments;
pub mod ai_chat_operations;
pub mod ai_conversations;
pub mod ai_gateway_config;
pub mod ai_gateway_objects;
pub mod ai_goals;
pub mod ai_messages;
pub mod ai_model_catalog_entries;
pub mod ai_model_catalog_settings;
pub mod ai_pending_actions;
pub mod ai_provider_keys;
pub mod ai_provider_models;
pub mod ai_secret_slots;
pub mod ai_thread_artifacts;
pub mod ai_usage_logs;
pub mod ai_user_preferences;
pub mod alarm_notifications;
pub mod alarms;
pub mod analytics_goals;
// Cookieless tracking (ADR 109 D3).
pub mod analytics_identity_mode;
pub mod analytics_identity_salts;
pub mod analytics_ingest_keys;
pub mod analytics_person_deletions;
pub mod analytics_traffic_filters;
pub mod approval_requests;
pub mod approval_settings;
pub mod audience;
// Signed-in addresses (ADR 065 D8).
pub mod autofix_incident_events;
pub mod autofix_incidents;
pub mod cross_project_trace_refs;
pub mod gate_codes;
pub mod gate_keys;
pub mod gate_sessions;
// Agent entities (renamed from autopilot)
pub mod agent_run_logs;
pub mod agent_runs;
pub mod agent_secrets;
pub mod identical_build_mode;
pub mod identical_builds;
pub mod image_name_cleanups;
pub mod image_ownership_identity;
pub mod project_agents;
pub mod project_autofix_settings;
pub mod project_mcp_definitions;
pub mod project_secrets;
pub mod project_skill_definitions;
// Legacy autopilot entities (kept for migration compatibility)
pub mod api_keys;
pub mod audit_chain_links;
pub mod audit_chain_pending;
pub mod audit_chain_state;
pub mod audit_logs;
pub mod autopilot_configs;
pub mod autopilot_run_logs;
pub mod autopilot_runs;
pub mod backup_alerts;
pub mod backup_schedule_services;
pub mod backup_schedules;
pub mod backups;
pub mod challenge_sessions;
pub mod cli_login_sessions;
pub mod cloud_analytics_write_mode;
pub mod cloud_backup_mirror_cursors;
pub mod cloud_backup_mirror_states;
pub mod cloud_telemetry_backfills;
pub mod cloud_telemetry_bulk_job_projects;
pub mod cloud_telemetry_bulk_jobs;
pub mod cloud_telemetry_fidelity;
pub mod cloud_telemetry_outbox;
pub mod cloud_telemetry_write_mode;
pub mod cloudflare_access_providers;
pub mod cron_executions;
pub mod crons;
pub mod custom_routes;
pub mod database_backup_schedules;
pub mod database_backups;
pub mod database_restores;
pub mod deleted_project_images;
pub mod delivery_profiles;
pub mod deployment_config;
pub mod deployment_container_logs;
pub mod deployment_containers;
pub mod deployment_domains;
pub mod deployment_jobs;
pub mod deployment_tokens;
pub mod deployments;
pub mod dns_instance_identity;
pub mod dns_managed_domains;
pub mod dns_managed_record_states;
pub mod dns_name_claims;
pub mod dns_name_conflicts;
pub mod dns_providers;
pub mod dns_query_log;
pub mod dns_reconciliation_runs;
pub mod dns_resolver_reports;
pub mod domain_certificate_settings;
pub mod domain_delivery_bindings;
pub mod domain_delivery_previews;
pub mod domains;
pub mod durable_job_deliveries;
pub mod durable_jobs;
pub mod egress_recording_changes;
pub mod email_attachment_contents;
pub mod email_domain_projects;
pub mod email_domains;
pub mod email_events;
pub mod email_idempotency_keys;
pub mod email_inbound_addresses;
pub mod email_inbound_attachments;
pub mod email_inbound_domains;
pub mod email_inbound_handled;
pub mod email_inbound_messages;
pub mod email_inbound_missed;
pub mod email_inbound_probes;
pub mod email_inbound_receipts;
pub mod email_inbound_recovery;
pub mod email_inbound_rule_sets;
pub mod email_inbound_unrouted;
pub mod email_links;
pub mod email_providers;
pub mod emails;
pub mod encryption_data_key_wraps;
pub mod encryption_data_keys;
pub mod encryption_installation;
pub mod encryption_key_doubts;
pub mod env_var_environments;
pub mod env_vars;
pub mod environment_delivery_settings;
pub mod environment_domains;
pub mod environment_image_sources;
pub mod environment_postgres_login_settings;
pub mod environment_postgres_logins;
pub mod environments;
pub mod experiment_exposures;
pub mod experiment_safety_settings;
pub mod experiments;
pub mod external_images;
pub mod external_service_backups;
pub mod external_service_health_checks;
pub mod external_service_tls;
pub mod external_services;
pub mod feature_flag_environments;
pub mod feature_flags;
pub mod funnel_steps;
pub mod funnels;
pub mod git_connection_scope;
pub mod git_provider_connections;
pub mod git_providers;
pub mod github_manifest_states;
pub mod ingress_connector_nodes;
pub mod ingress_connectors;
pub mod ingress_hostname_choices;
pub mod ingress_publications;
pub mod internal_access_grants;
pub mod internal_access_sandbox_grants;
pub mod ip_access_control;
pub mod ip_geolocations;
pub mod managed_service_certificate_authorities;
pub mod mesh_links;
pub mod network_config;
pub mod node_dns_state;
pub mod node_enrollment_tokens;
pub mod node_mesh_reports;
pub mod node_pairings;
pub mod node_public_ingress;
pub mod node_route_state;
pub mod node_ssh_enrollments;
pub mod nodes;
pub mod notification_preferences;
pub mod notification_providers;
pub mod notification_route_projects;
pub mod notification_route_providers;
pub mod notification_routes;
pub mod notifications;
pub mod oauth_states;
pub mod oidc_login_states;
pub mod oidc_providers;
pub mod oidc_role_mappings;
pub mod on_demand_cert_attempts;
pub mod orphaned_service_containers;
pub mod performance_metrics;
pub mod postgres_login_handovers;
pub mod postgres_major_upgrades;
pub mod preset;
pub mod project_analytics_settings;
pub mod project_custom_domains;
pub mod project_data_purges;
pub mod project_delivery_settings;
pub mod project_deployment_api_access;
pub mod project_deployment_counters;
pub mod project_edge_rules;
pub mod project_ip_access_rules;
pub mod project_postgres_login_settings;
pub mod project_postgres_logins;
pub mod project_services;
pub mod project_telemetry_write_intervals;
pub mod projects;
pub mod proxy_logs;
pub mod proxy_route_state;
pub mod reachability_plans;
pub mod reachability_runs;
pub mod reachability_transitions;
pub mod registry_login_projects;
pub mod registry_logins;
pub mod renewal_attempts;
pub mod repositories;
pub mod request_sessions;
pub mod restore_runs;
pub mod roles;
pub mod s3_sources;
pub mod saved_insights;
pub mod schedule_runs;
pub mod secret_compose_services;
pub mod secret_environments;
pub mod secrets;
pub mod security_notification_destinations;
pub mod security_notification_settings;
pub mod service_data_imports;
pub mod service_endpoints;
pub mod service_member_postgres_login_guards;
pub mod service_members;
pub mod sessions;
pub mod shield_bypass_tokens;
pub mod shield_events;
pub mod shield_observed;
pub mod shield_operator_entries;
pub mod shield_snapshots;
pub mod shield_sources;
pub mod source_bundles;
pub mod source_type;
pub mod sso_role_elevations;
pub mod stateless_control_plane;
pub mod static_asset_cache;
pub mod static_bundles;
pub mod suppressed_recipients;
pub mod surveys;
pub mod tailnet_serve_entries;
pub mod tailnet_serve_refs;
pub mod template_instantiations;
pub mod tls_acme_certificates;
pub mod traefik_discovered_routes;
pub mod traefik_route_certificates;
pub mod types;
pub mod upstream_config;
pub mod user_login_guards;
pub mod user_mfa_enrollments;
pub mod user_mfa_guards;
pub mod user_oidc_identities;
pub mod user_password_recipients;
pub mod user_roles;
pub mod user_sign_in_networks;
pub mod user_sso_link_permits;
pub mod users;

// Teams + project-scoped RBAC entities
pub mod project_creators;
pub mod project_team_access;
pub mod team_members;
pub mod team_role;
pub mod teams;

pub use team_role::{TeamRole, TeamRoleParseError};

// OpenTelemetry entities

pub mod events;
pub mod session_replay_events;
pub mod session_replay_ingest_batches;
pub mod session_replay_sessions;
pub mod settings;
pub mod telemetry_gap_windows;
pub mod vault_access_events;
pub mod visitor;
pub mod visitor_identity_source;

// Error tracking entities
pub mod error_alert_fires;
pub mod error_alert_rules;
pub mod error_events;
pub mod error_group_environments;
pub mod error_groups;
pub mod error_inbound_filters;
pub mod error_releases;
pub mod project_dsns;
pub mod project_group_env_vars;
pub mod project_group_members;
pub mod project_group_routes;
pub mod project_groups;
pub mod source_files;
pub mod source_maps;

// Status page entities
pub mod status_checks;
pub mod status_incident_updates;
pub mod status_incidents;
pub mod status_monitor_interval_changes;
pub mod status_monitors;
pub mod status_page_domains;
pub mod status_page_maintenance_monitors;
pub mod status_page_maintenances;
pub mod status_page_monitors;
pub mod status_page_notices;
pub mod status_page_subscribers;
pub mod status_page_webhook_deliveries;
pub mod status_page_webhooks;
pub mod status_pages;

// Metrics alert rules
pub mod monitoring_alert_rules;

// Metric dashboards (saved per-project dashboard layouts)
pub mod metric_dashboards;

// Metric alert rules (first-class metric-centric alerting)
pub mod metric_alert_rules;

// OTel span attribute facets (pre-allocated slot columns for fast filtering)
pub mod otel_span_facets;

// Webhook entities
pub mod webhook_deliveries;
pub mod webhook_outbox;
pub mod webhook_outbox_targets;
pub mod webhooks;

// Revenue tracking entities
pub mod revenue_customers_state;
pub mod revenue_events;
pub mod revenue_integrations;
pub mod revenue_subscriptions_state;

// Vulnerability scanner entities
pub mod vulnerabilities;
pub mod vulnerability_scans;

// Log aggregator entities
pub mod log_chunks;
pub mod log_events;
pub mod log_ingest_keys;
pub mod log_purge_cutoffs;
pub mod log_saved_searches;

// Standalone sandbox API (Vercel-compatible)
pub mod sandbox_access_authorities;
pub mod sandbox_access_authorizations;
pub mod sandbox_access_delivery;
pub mod sandbox_access_runtimes;
pub mod sandbox_events;
pub mod sandbox_image_preparations;
pub mod sandbox_preview_hosts;
pub mod sandbox_retention_clock;
pub mod sandbox_service_assignments;
pub mod sandbox_services;
pub mod sandbox_snapshots;
pub mod sandboxes;

// Workflow memory
pub mod workflow_blob_cleanup;
pub mod workflow_child_cleanup_cursor;
pub mod workflow_credentials;
pub mod workflow_environment_settings;
pub mod workflow_events;
pub mod workflow_journal_cleanup;
pub mod workflow_managed_runs;
pub mod workflow_memory;
pub mod workflow_prepared_child_inputs;
pub mod workflow_project_keys;
pub mod workflow_runs;
pub mod workflow_steps;

pub mod prelude;

pub mod compose_placements;
pub mod compose_security;
pub mod compose_security_policies;
pub mod compose_security_policy_changes;
pub mod compose_validation_reports;

pub mod compose_security_legacy_migrations;

pub mod http_checks;

pub mod env_var_history;
pub mod secret_history;

pub mod workload_events;
pub mod workload_instances;
pub mod workloads;
// ADR-055 Phase 8: ingress endpoints and access policies
pub mod control_plane_node_settings;
pub mod ingress_access_policies;
pub mod ingress_endpoints;
pub mod ingress_login_grants;
pub mod ingress_mode;
pub mod network_policy_profiles;
pub mod network_policy_rules;
pub mod network_policy_settings;
pub mod network_policy_state;
pub mod node_network_policy_modes;
// ADR-055 Phase 5: deployment workload mode and node resource settings
pub mod environment_workload_mode;
pub mod node_resource_settings;

// ADR-055 Phase 4: databases onto the workload plane
pub mod external_service_workload_mode;

// ADR-055 Phase 9: volumes for deployments; backups as jobs
pub mod workload_volume_attachments;
pub mod workload_volumes;

// ADR-143: public TCP and UDP ports
pub mod public_port_handovers;
pub mod public_port_pools;
pub mod workload_public_ports;
// ADR-055 Phase 10: functions
pub mod functions;
// ADR-055 Phase 10: Firecracker for deployments
pub mod environment_workload_isolation;
// ADR-137: how an environment's deployments receive credentials
pub mod environment_credential_delivery;

pub mod access_bundle_revision_services;
pub mod access_bundle_revisions;
pub mod access_bundles;
pub mod access_consumers;
pub mod access_grants;
pub mod access_service_audit_scopes;
pub mod access_service_revisions;
pub mod access_services;
pub mod access_sessions;
pub mod access_vault_links;
pub mod access_vault_service_history;
pub mod access_vault_services;
pub mod access_vaults;
pub mod external_plugin_actors;
pub mod plugin_chat_watches;
pub mod plugin_rules;
pub mod plugin_service_reservations;
pub mod plugin_watch_deliveries;
pub mod plugin_watch_events;

pub mod workflow_grants;

pub mod workflow_deployment_drains;

pub mod workflow_dev_requests;
pub mod workflow_dev_sessions;
