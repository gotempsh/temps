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
 * failed read here cannot leave one behind). The server decides from the
 * node's state when the request arrives: while the node is lost, its
 * container and data stay there, recorded as orphaned; once it is back they
 * are deleted. The confirmation says both instead of promising either. Any other service is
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
      'It is also unlinked from every project linked to it. Its node is ' +
      'lost, so while it stays lost the service is deleted from Temps ' +
      'without reaching that node: its container and data stay there, ' +
      'recorded as orphaned in the audit log, for you to clean up if the ' +
      'node comes back. If the node is back by the time you confirm, the ' +
      'container and its data are deleted with the service.',
  }
}
