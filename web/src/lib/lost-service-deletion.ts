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
 * its node's agent), so its deletion takes the project links with it, and
 * says so; its container on the lost node is recorded as orphaned. Any
 * other service is deleted as before, refused while it is still linked.
 */
export function serviceDeletionPlan(
  status: string,
  linkedProjects: number
): ServiceDeletionPlan {
  const removed =
    'All data associated with this service will be permanently removed.'
  if (status !== LOST_SERVICE_STATUS || linkedProjects === 0) {
    return { unlink: false, consequences: removed }
  }
  const projects =
    linkedProjects === 1 ? 'the 1 project' : `the ${linkedProjects} projects`
  return {
    unlink: true,
    consequences:
      `${removed} Its node is lost, so it is also unlinked from ${projects} ` +
      'linked to it, and its container on that node is recorded as orphaned.',
  }
}
