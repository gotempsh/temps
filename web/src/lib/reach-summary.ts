// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Whether visitors can get to an app, as the lists say it beside whether the
 * app answers. The two are different statuses and are never merged into one:
 * an app can be up and not reachable (DNS, a tunnel, a certificate), and a
 * route can be fine while the app is down.
 *
 * Reachable does not have to mean public: an address Temps opened from its
 * own server is reachable for the people on that network, or on that
 * computer, and the words say which. Whether the internet gets in is said
 * beside it.
 */

/** Who can open an address, as far as Temps checked (the API's `ReachExtent`). */
export type ReachExtent = 'this_computer' | 'network' | 'internet'

/**
 * Whether this browser runs on the computer Temps runs on: the console was
 * opened at a name that only opens there. Any other name may still be the
 * same computer; it is not claimed to be.
 */
export function isOnServerComputer(
  host: string = typeof window === 'undefined' ? '' : window.location.hostname
): boolean {
  return (
    isLocalOnlyAddress(host) ||
    /^127\.\d+\.\d+\.\d+$/.test(host) ||
    host === '[::1]' ||
    host === '::1'
  )
}

/**
 * The one way the console says how far an address reaches. A `localhost` or
 * `localho.st` address opens on the computer Temps runs on:
 * "this computer" only when that is where the reader sits.
 */
export function extentLabel(
  extent: ReachExtent | null | undefined,
  onServer: boolean = isOnServerComputer()
): string | undefined {
  switch (extent) {
    case 'internet':
      return 'Reachable'
    case 'network':
      return 'Reachable on your network'
    case 'this_computer':
      return onServer
        ? 'Reachable on this computer'
        : 'Reachable on the server only'
    default:
      return undefined
  }
}

const SHORT_LABELS: Record<string, string> = {
  'Reachable on your network': 'On your network',
  'Reachable on this computer': 'On this computer',
  'Reachable on the server only': 'Server only',
  'Not reachable from the internet': 'Not reachable',
}

/**
 * The same status where a phone leaves no room for all of it, so it does not
 * squeeze out the names beside it. The full words stay in its tooltip and for
 * screen readers.
 */
export function shortReachLabel(label: string): string {
  return SHORT_LABELS[label] ?? label
}

/** What was checked, and what was not. */
export function extentDetail(
  extent: ReachExtent | null | undefined,
  onServer: boolean = isOnServerComputer()
): string | undefined {
  switch (extent) {
    case 'internet':
      return 'Anyone it is for can open it from the internet.'
    case 'network':
      return 'Temps opened it from its own server, so people on that network can. Other subnets and VPN clients were not checked. The internet cannot open it.'
    case 'this_computer':
      return onServer
        ? 'Temps opened it on this computer, where it runs. Other computers were not checked.'
        : 'Temps opened it on the computer it runs on. Yours was not checked. To open it from here, add an address for your network.'
    default:
      return undefined
  }
}

/** The slice of the API's `ReachSummary` these helpers read. */
export interface ReachSummaryInput {
  /** `reachable` | `partly_reachable` | `not_reachable` | `local_only` | `unknown` */
  state: string
  reachable: number
  total: number
  reason?: string | null
  /** Who can open its best address; absent when none is known to open. */
  extent?: ReachExtent | null
  /** How many addresses open on this server's network or computer only. */
  internal?: number
  /** One of its addresses was open from the internet and no longer is. */
  lost_internet?: boolean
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
  reach: ReachSummaryInput | null | undefined,
  onServer: boolean = isOnServerComputer()
): ReachStatus | undefined {
  const inside =
    reach?.extent === 'network' || reach?.extent === 'this_computer'
  if (reach?.lost_internet && reach.extent !== 'internet')
    // Set up for everyone and broken for them. It opening on the network
    // does not make up for that.
    return {
      tone: 'bad',
      label: 'Not reachable from the internet',
      detail: withReason(
        inside
          ? `It was open from the internet and no longer is. ${extentLabel(reach.extent, onServer)}.`
          : 'It was open from the internet and no longer is.',
        reach.reason
      ),
    }
  if (reach?.lost_internet)
    // Another address still lets the internet in, so the app is not cut off;
    // whoever uses the one that moved is.
    return {
      tone: 'warn',
      label:
        reach.state === 'partly_reachable'
          ? `${reach.reachable} of ${reach.total} reachable`
          : 'Partly reachable',
      detail: withReason(
        'One of its addresses was open from the internet and no longer is. Visitors can still get to it at another.',
        reach.reason
      ),
    }
  // `reachable` counts the addresses that open for the people each is for,
  // private ones too; `internal` the others that open inside only.
  const internal = reach?.internal ?? 0
  const opens = (reach?.reachable ?? 0) + internal
  if (
    reach?.state === 'partly_reachable' &&
    reach.extent === 'internet' &&
    opens >= reach.total
  )
    return {
      tone: 'ok',
      label: 'Reachable',
      detail: `Every address it has opens: ${internal} of ${reach.total} on your network only, not from the internet.`,
    }
  if (reach?.extent === 'network' && opens < reach.total)
    return {
      tone: 'warn',
      label: `${opens} of ${reach.total} reachable on your network`,
      detail: withReason(
        reach.state === 'not_reachable'
          ? 'The rest open for nobody.'
          : 'The rest are not known to open for anyone.',
        reach.reason
      ),
    }
  // It has an address for others, which is broken. That the local one beside
  // it opens on the server is no use to them.
  if (reach?.state === 'not_reachable' && reach.extent === 'this_computer')
    return {
      tone: 'bad',
      label: 'Not reachable',
      detail: withReason(
        'It is not known to open outside the computer Temps runs on.',
        reach.reason
      ),
    }
  // The same while one of the addresses for others is still undecided: that
  // it opens here settles nothing about them, and the reason says what is
  // known. `local_only` is the state of an app without such an address.
  if (reach?.state === 'unknown' && reach.extent === 'this_computer')
    return {
      tone: 'idle',
      label: extentLabel(reach.extent, onServer) ?? '',
      detail: withReason(
        'It is not known to open outside the computer Temps runs on.',
        reach.reason
      ),
    }
  if (reach && inside)
    return {
      // An address that opens only on the server is no use from here.
      tone: reach.extent === 'network' || onServer ? 'ok' : 'idle',
      label: extentLabel(reach.extent, onServer) ?? '',
      detail: extentDetail(reach.extent, onServer) ?? '',
    }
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
        label: onServer ? 'This computer only' : 'The server only',
        detail: onServer
          ? 'Its only address is for this computer. Add a domain to let others in.'
          : 'Its only address is for the computer Temps runs on. Add a domain to open it from anywhere else.',
      }
    default:
      return undefined
  }
}

/**
 * The second status beside "Up" or "Down", when there is something to say:
 * `undefined` for an app visitors can simply reach. One that is reachable
 * without being public says how far.
 */
export function reachNote(
  reach: ReachSummaryInput | null | undefined,
  onServer: boolean = isOnServerComputer()
): ReachStatus | undefined {
  const status = reachStatus(reach, onServer)
  if (!status) return undefined
  const everywhere =
    status.tone === 'ok' && (!reach?.extent || reach.extent === 'internet')
  if (everywhere) return undefined
  return {
    ...status,
    label: status.label.charAt(0).toLowerCase() + status.label.slice(1),
  }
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
