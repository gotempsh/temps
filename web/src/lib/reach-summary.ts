// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Whether visitors can get to an app, as the lists say it beside whether the
 * app answers. The two are different statuses and are never merged into one:
 * an app can be up and not reachable (DNS, a tunnel, a certificate), and a
 * route can be fine while the app is down.
 */

/** The slice of the API's `ReachSummary` these helpers read. */
export interface ReachSummaryInput {
  /** `reachable` | `partly_reachable` | `not_reachable` | `local_only` | `unknown` */
  state: string
  reachable: number
  total: number
  reason?: string | null
}

export interface ReachStatus {
  tone: 'ok' | 'warn' | 'bad' | 'idle'
  /** On its own: "Reachable", "1 of 2 reachable", "Not reachable". */
  label: string
  /** What it means, and the reason reachability gave when there is one. */
  detail: string
}

const withReason = (lead: string, reason?: string | null) =>
  reason ? `${lead} ${reason}` : lead

/**
 * What a reach summary says, or `undefined` when reachability has not judged
 * the app (no claim is made then).
 */
export function reachStatus(
  reach: ReachSummaryInput | null | undefined
): ReachStatus | undefined {
  switch (reach?.state) {
    case 'reachable':
      return {
        tone: 'ok',
        label: 'Reachable',
        detail: 'Visitors can get to it at every address it has.',
      }
    case 'partly_reachable':
      return {
        tone: 'warn',
        label: `${reach.reachable} of ${reach.total} reachable`,
        detail: withReason(
          `Visitors can get to it at ${reach.reachable} of its ${reach.total} addresses.`,
          reach.reason
        ),
      }
    case 'not_reachable':
      return {
        tone: 'bad',
        label: 'Not reachable',
        detail: withReason(
          'Visitors cannot get to it at any address it has.',
          reach.reason
        ),
      }
    case 'local_only':
      // Not a failure: nothing was set up for anyone else to get in.
      return {
        tone: 'idle',
        label: 'This computer only',
        detail:
          'Its only address opens on this computer. Add a domain to let others in.',
      }
    default:
      return undefined
  }
}

/**
 * The second status beside "Up" or "Down", when there is something to say:
 * `undefined` for an app visitors can simply reach.
 */
export function reachNote(
  reach: ReachSummaryInput | null | undefined
): ReachStatus | undefined {
  const status = reachStatus(reach)
  if (!status || status.tone === 'ok') return undefined
  return { ...status, label: status.label.toLowerCase() }
}

/**
 * Names that only ever open on the computer they are typed on. Kept in sync
 * with `is_local_only` in the server's reachability checks.
 */
export function isLocalOnlyAddress(address: string): boolean {
  const host = address.replace(/\.$/, '').toLowerCase()
  return ['localhost', 'localho.st'].some(
    (base) => host === base || host.endsWith(`.${base}`)
  )
}
