// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keeping a service's recorded overlay address in step with the container
//! an in-place restore leaves it with: the restored one, or the original
//! a failed restore's rollback recreated.

use super::*;

/// Whether an in-place restore of `target` recreated a container on this
/// host whose service record names its overlay address: a standalone
/// service on the control plane (a worker's database is recreated by its
/// agent, which reports its address; a cluster keeps its members).
pub(super) fn in_place_recreates_local_container(
    target: &temps_entities::external_services::Model,
) -> bool {
    target.node_id.is_none() && target.topology != "cluster"
}

/// Whether an in-place restore of `target` that failed may have recreated
/// its container here: only once it began writing to the target (the data
/// swap, whose rollback recreates the original container).
pub(super) fn failed_in_place_recreated_local_container(
    target: &temps_entities::external_services::Model,
    writes_started: bool,
) -> bool {
    writes_started && in_place_recreates_local_container(target)
}

/// Point `service_id`'s internal DNS record at the address its container
/// has after the restore. Best effort: the restore is done, and a failure
/// here is logged with what it leaves stale.
pub(super) async fn resync_restored_service_address(
    mgr: &Arc<ExternalServiceManager>,
    run_id: i32,
    service_id: i32,
) {
    match mgr.register_standalone_service_dns(service_id).await {
        Ok(Some(fqdn)) => info!(
            run_id,
            service_id, %fqdn, "Restored service's internal record names its container's overlay address"
        ),
        Ok(None) => {}
        Err(error) => warn!(
            run_id,
            service_id,
            %error,
            "Restore run {run_id} could not update service {service_id}'s internal DNS record \
             after recreating its container; it may name the old address until the service is \
             restarted"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::crashed_run_service;
    use super::*;

    /// A restore that recreates a container keeps its recorded address in
    /// sync. Only a standalone database on this host has a container the
    /// restore recreated here.
    #[test]
    fn only_a_local_standalone_service_has_its_address_resynced() {
        let mut service = crashed_run_service();
        assert!(in_place_recreates_local_container(&service));
        service.node_id = Some(4);
        assert!(!in_place_recreates_local_container(&service));
        service.node_id = None;
        service.topology = "cluster".to_string();
        assert!(!in_place_recreates_local_container(&service));
    }

    /// Greptile on #2305: a failed in-place restore whose rollback
    /// recreated the original container left it off the overlay until the
    /// next repair pass. Once the restore wrote to the target, a failure
    /// re-attaches it too; before that, nothing was recreated.
    #[test]
    fn a_failed_in_place_restore_resyncs_only_once_it_touched_the_target() {
        let mut service = crashed_run_service();
        assert!(failed_in_place_recreated_local_container(&service, true));
        assert!(!failed_in_place_recreated_local_container(&service, false));
        service.node_id = Some(4);
        assert!(!failed_in_place_recreated_local_container(&service, true));
    }
}
