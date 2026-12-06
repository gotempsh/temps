// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** `external_services.status` of a service whose node is lost. */
export const LOST_SERVICE_STATUS = 'unavailable'

export interface ServiceDeletionPlan {
  /** Unlink the service from its projects in the same call. */
  unlink: boolean
  /** What the confirmation says the deletion does. */
  consequences: string
}

/**
 * How the console deletes a service. A service on a lost node cannot be
 * unlinked on its own (a storage service's credentials are revoked through
 * its node's agent), so its deletion always takes every project link with
 * it (none is fine; the server lists the links itself, so a partial or
 * failed read here cannot leave one behind). Nothing on the lost node is
 * reached: its container and data stay there, recorded as orphaned, and the
 * confirmation says so instead of promising erasure. Any other service is
 * deleted as before, refused while it is still linked.
 */
export function serviceDeletionPlan(status: string): ServiceDeletionPlan {
  if (status !== LOST_SERVICE_STATUS) {
    return {
      unlink: false,
      consequences:
        'All data associated with this service will be permanently removed.',
    }
  }
  return {
    unlink: true,
    consequences:
      'Its node is lost, so the service is deleted from Temps without ' +
      'reaching that node: it is also unlinked from every project linked to ' +
      'it, and its container and data stay on the lost node, recorded as ' +
      'orphaned in the audit log, for you to clean up there if the node ' +
      'comes back.',
  }
}
