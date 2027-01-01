// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Applies the domain Temps Cloud points at a server it hosts, at the start of
//! `temps serve` (ADR-045 Amendment 4), and says what became of it.

use std::path::Path;

use temps_cloud::{CloudEnrollmentActor, SuppliedAppDomain};
use tracing::{debug, error, info, warn};

pub(super) async fn apply(
    config: &temps_config::ConfigService,
    audit: &dyn temps_core::AuditLogger,
    bootstrap_file: &Path,
) {
    let outcome = temps_cloud::apply_supplied_app_domain(config, bootstrap_file).await;
    match &outcome {
        SuppliedAppDomain::Applied { domain, .. } => info!(
            preview_domain = %domain,
            "preview domain set to the one Temps Cloud points at this server"
        ),
        SuppliedAppDomain::OperatorChose => {
            debug!("the operator set a preview domain; Temps Cloud's is not used")
        }
        SuppliedAppDomain::Refused { reason } => warn!(
            %reason,
            "the domain Temps Cloud supplied for applications was not used. Set a preview \
             domain in Settings"
        ),
        SuppliedAppDomain::Failed { reason } => error!(
            %reason,
            "the domain Temps Cloud supplied for applications could not be saved. Set a \
             preview domain in Settings"
        ),
        SuppliedAppDomain::NotSupplied | SuppliedAppDomain::Unchanged => {}
    }
    temps_cloud::record_app_domain_bootstrap_audit(
        audit,
        CloudEnrollmentActor::UnattendedBootstrap,
        &outcome,
    )
    .await;
}
