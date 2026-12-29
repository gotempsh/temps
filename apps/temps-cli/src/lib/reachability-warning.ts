// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The reachability warning a finished deploy carries (ADR 068 D5), as
 * `temps deploy` prints it. The words match the block the server writes at
 * the end of the deploy log, so the terminal and the console say the same.
 */

export interface ReachabilityFix {
  kind: string
  label: string
  href?: string | null
  command?: string | null
}

export interface ReachabilityWarning {
  environment_id: number
  environment: string
  headline: string
  reason: string
  fixes: ReachabilityFix[]
}

function lowerFirst(text: string): string {
  return text.length > 0 ? text[0]!.toLowerCase() + text.slice(1) : text
}

export function reachabilityWarningLines(warning: ReachabilityWarning): string[] {
  const lines = [`⚠ ${warning.headline}:`, `  ${warning.reason}`]
  if (warning.fixes.length === 0) return lines
  lines.push('  Make it reachable:')
  warning.fixes.forEach((fix, index) => {
    const label = lowerFirst(
      fix.command ? `${fix.label}: ${fix.command}` : fix.label,
    )
    lines.push(index === 0 ? `    • ${label}` : `    • or ${label}`)
  })
  return lines
}

/**
 * The environment's link: the primary address the server names, then the
 * first domain (which the server already orders primary first). `null` when
 * the server knows nobody can reach it.
 */
export function primaryEnvironmentUrl(environment: {
  domains?: string[]
  primary_url?: string | null
  no_address_reason?: string | null
}): string | null {
  if (environment.no_address_reason) return null
  const candidate = environment.primary_url ?? environment.domains?.[0]
  if (!candidate) return null
  return /^https?:\/\//i.test(candidate) ? candidate : `https://${candidate}`
}

/** Who can open an address, as far as the server checked. */
export type ReachExtent = 'this_computer' | 'network' | 'internet'

/**
 * Whether this CLI runs on the computer Temps runs on: it talks to the API
 * at a name that only opens there. Any other name may still be the same
 * computer; it is not claimed to be.
 */
export function isOnServerComputer(apiUrl: string): boolean {
  let host: string
  try {
    host = new URL(apiUrl).hostname.toLowerCase()
  } catch {
    return false
  }
  return (
    host === '[::1]' ||
    /^127\.\d+\.\d+\.\d+$/.test(host) ||
    ['localhost', 'localho.st'].some(
      (base) => host === base || host.endsWith(`.${base}`),
    )
  )
}

/**
 * How far an address reaches, close to the words the console uses. `null` when it
 * is not known to open for anyone.
 */
export function extentLabel(
  extent: ReachExtent | null | undefined,
  onServer: boolean,
): string | null {
  switch (extent) {
    case 'internet':
      return 'Reachable'
    case 'network':
      return 'Reachable on your network, not from the internet'
    case 'this_computer':
      // Not "this computer": an API at localhost can be an SSH tunnel's end.
      return onServer
        ? 'Reachable on the computer Temps runs on'
        : 'Reachable on the server only. This computer was not checked'
    default:
      return null
  }
}

/**
 * What to say beside an environment's link when it is not simply public:
 * nothing for a public one, or for one the server said nothing about.
 */
export function primaryExtentNote(
  environment: { primary_extent?: ReachExtent | null },
  apiUrl: string,
): string | null {
  if (!environment.primary_extent || environment.primary_extent === 'internet') return null
  return extentLabel(environment.primary_extent, isOnServerComputer(apiUrl))
}

const EXTENTS = ['internet', 'network', 'this_computer'] as const

/** The widest reach any of the addresses has, as far as the server checked. */
function widestExtent(addresses: { extent?: ReachExtent | null }[]): ReachExtent | undefined {
  return EXTENTS.find((extent) => addresses.some((address) => address.extent === extent))
}

/**
 * The URL to show beside `environmentReachLabel`, so the two never speak of
 * different addresses: the environment's own link while it is one of those
 * that reach that far, else the one that does, at the URL that opened.
 */
export function environmentReachUrl(
  reach: {
    addresses: {
      address: string
      extent?: ReachExtent | null
      source?: string
      way_in?: string | null
      internal?: { url?: string | null } | null
    }[]
    primary_address?: { address: string } | null
  },
  mainUrl: string,
): string {
  const extent = widestExtent(reach.addresses)
  const candidates = reach.addresses.filter((address) => extent && address.extent === extent)
  const named = (host: string | undefined) =>
    candidates.find((address) => address.address.toLowerCase() === host?.toLowerCase())
  const own = named(hostOf(mainUrl))
  const best = own ?? named(reach.primary_address?.address) ?? candidates[0]
  if (!best) return mainUrl
  if (best.internal?.url) return best.internal.url
  if (best === own) return mainUrl
  // A tunnel, a CDN or another proxy in front answers over HTTPS, which is how
  // the server asked it. So does a custom domain that is open from the
  // internet, unless the HTTPS listener of the environment's own link serves
  // it: a worker has ports of its own. Everything else is served by the same
  // listener as that link, at its scheme and port.
  const sameHttpsListener = best.way_in === 'direct:control-plane' && /^https:/i.test(mainUrl)
  const overHttps =
    best.source === 'tunnel_host' ||
    (extent === 'internet' && best.source === 'custom_domain' && !sameHttpsListener) ||
    /^(tunnel|cdn|forwarded)(:|$)/.test(best.way_in ?? '')
  return overHttps ? `https://${best.address}` : onListenerOf(mainUrl, best.address)
}

/** `host` at the scheme and port of `url`; over HTTPS when that is no URL. */
function onListenerOf(url: string, host: string): string {
  try {
    const { protocol, port } = new URL(url)
    return `${protocol}//${host}${port ? `:${port}` : ''}`
  } catch {
    return `https://${host}`
  }
}

function hostOf(url: string): string | undefined {
  try {
    return new URL(/^https?:\/\//i.test(url) ? url : `https://${url}`).hostname
  } catch {
    return undefined
  }
}

/** The reach of an environment over all its addresses, in one line. */
export function environmentReachLabel(
  addresses: {
    state: string
    extent?: ReachExtent | null
    lost_internet_at?: string | null
  }[],
  onServer: boolean,
): string | null {
  const best = widestExtent(addresses)
  const label = extentLabel(best, onServer)
  const lost = addresses.some((address) => address.lost_internet_at)
  if (lost && best === 'internet')
    return `${label}, but one of its addresses is no longer open from the internet`
  if (lost)
    return label
      ? `Not reachable from the internet any more. ${label}`
      : 'Not reachable from the internet any more'
  if (label) return label
  const settled = addresses.length > 0 && addresses.every((a) => a.state === 'not_reachable')
  return settled ? 'Not reachable' : null
}
