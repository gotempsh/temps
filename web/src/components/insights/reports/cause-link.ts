// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { CandidateCause } from '@/api/client/types.gen'
import { settingsSectionPath } from '@/lib/project-settings-sections'

/**
 * Request logs for a route cause, whose id is `<METHOD> <path>`: the method
 * and the path are separate filters there.
 */
function routeLogsHref(project: string, id: string): string {
  const match = /^([A-Z]+) (\S.*)$/.exec(id)
  const params = new URLSearchParams(
    match ? { method: match[1], path: match[2] } : { path: id }
  )
  return `${project}/request-logs?${params.toString()}`
}

/**
 * The console page of a likely cause, built from its kind and id (never from
 * `api_path`, which is an API route). `null` when the cause has no page.
 */
export function causeHref(
  cause: CandidateCause,
  projectSlug: string
): string | null {
  const project = `/projects/${projectSlug}`
  switch (cause.kind) {
    case 'deployment':
      return `${project}/deployments/${encodeURIComponent(cause.id)}`
    case 'flag_change':
      return `${project}/${settingsSectionPath('delivery', 'feature-flags')}`
    case 'experiment': {
      // `<experiment id>:<started|stopped>`
      const id = cause.id.split(':')[0]
      return /^\d+$/.test(id) ? `${project}/analytics/experiments/${id}` : null
    }
    case 'error_group':
      return `${project}/errors/${encodeURIComponent(cause.id)}`
    case 'channel_shift':
      return `${project}/analytics/segments/channel/${encodeURIComponent(cause.id)}`
    case 'route_shift':
      return routeLogsHref(project, cause.id)
    case 'uptime_incident':
      return `${project}/status-pages`
  }
}

/** Every kind of change the explanation checks, in plain words. */
export const CANDIDATE_SOURCES =
  'deployments, flag changes, experiments, incidents, errors, routes and channels'
