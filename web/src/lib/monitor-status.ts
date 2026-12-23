// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** What a monitor's latest check says, and why. */

interface LatestCheck {
  current_status: string
  last_check_message?: string | null
  last_check_http_status?: number | null
}

/** The status, as the monitor page names it. */
export function monitorStatusLabel(check: LatestCheck): string {
  switch (check.current_status) {
    case 'operational':
      return 'Operational'
    case 'degraded':
      return 'Degraded'
    case 'partial_outage':
      return 'Partial outage'
    case 'major_outage':
      return 'Major outage'
    case 'no_address':
      return 'Nothing to check'
    case 'unknown':
      // A check that ran and could not tell says why; no check says nothing.
      return check.last_check_message ? 'Unverified' : 'Unknown'
    default:
      return check.current_status
  }
}

/** The non-2xx code an operational check accepted, or `null`. */
function acceptedCode(check: LatestCheck): number | null {
  const code = check.last_check_http_status
  if (check.current_status !== 'operational' || code == null) return null
  return code >= 200 && code < 300 ? null : code
}

/** "returning HTTP 401", for a healthy application that answers one. */
export function returningNote(check: LatestCheck): string | null {
  const code = acceptedCode(check)
  return code === null ? null : `returning HTTP ${code}`
}

/** Why the check has its status; `null` when there is nothing to add. */
export function monitorStatusReason(check: LatestCheck): string | null {
  const message = check.last_check_message?.trim()
  if (!message) return null
  // The note beside the status already says it.
  if (message === `Returning HTTP ${acceptedCode(check)}`) return null
  return message
}

/** A response time that rounds to 0 is still a response. */
export function formatResponseTime(ms: number | null | undefined): string {
  if (ms == null) return '—'
  if (ms < 1) return '<1 ms'
  return `${Math.round(ms)} ms`
}
