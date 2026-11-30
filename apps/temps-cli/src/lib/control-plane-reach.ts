// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Whether deployed containers can reach Temps (`GET /system/control-plane-reach`),
 * as `temps deploy` and `temps platform reach` print it. Every deployment is
 * given `TEMPS_API_URL`; its telemetry and error reports go to the same
 * address, so an app that cannot reach it loses them in silence.
 */

export interface ControlPlaneReach {
  /** What every deployment receives as `TEMPS_API_URL`. */
  api_url: string
  state: 'reachable' | 'not_reachable' | 'unknown'
  reason: string
  fix?: string | null
  /** Console path of the page that fixes it. */
  setup_path?: string | null
  checked_at?: string | null
  alarm_id?: number | null
  since?: string | null
}

/**
 * The block a finished deploy ends with when deployed containers cannot
 * reach Temps. It is what the instance reports for every app, not a check of
 * the one just deployed. Empty when they can, and when Temps has not been
 * able to check yet.
 */
export function controlPlaneReachWarningLines(
  status: ControlPlaneReach | null | undefined,
  webUrl?: string | null,
): string[] {
  if (!status || status.state !== 'not_reachable') return []
  const lines = ['⚠ Deployed containers cannot reach this Temps instance:', `  ${status.reason}`]
  if (status.fix) lines.push(`    • ${status.fix}`)
  if (webUrl && status.setup_path) {
    lines.push(`    • Settings: ${webUrl.replace(/\/+$/, '')}${status.setup_path}`)
  }
  return lines
}

/** One word for the state, for a status line. */
export function controlPlaneReachLabel(state: ControlPlaneReach['state']): string {
  switch (state) {
    case 'reachable':
      return 'Reachable'
    case 'not_reachable':
      return 'Not reachable'
    case 'unknown':
      return 'Not checked'
  }
}
