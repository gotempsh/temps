// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The address apps can have before anyone owns a domain.
 *
 * A fresh instance names its apps `<app>.localho.st`, which every computer
 * resolves to itself: such a link works on the server and nowhere else. An
 * `<ip>.sslip.io` name resolves to that IP from everywhere, so an app named
 * under the address the browser already reaches this server at opens from
 * where the user sits, with no DNS to set up. `temps setup` uses the same
 * names for a server with a public address.
 */

import { isPrivateHost, parseIpv4 } from '@/lib/network-address'
import { isLocalOnlyAddress } from '@/lib/reach-summary'

const WILDCARD_DNS = 'sslip.io'

/** Who an address under this server's IP opens for. */
export type NetworkScope = 'network' | 'internet'

export interface NetworkAddress {
  /** What the preview domain becomes: `192-168-1-20.sslip.io`. */
  domain: string
  ip: string
  scope: NetworkScope
}

/**
 * Whether other computers can reach this server at the address, and who
 * they are; `null` for one that names no reachable server (loopback,
 * link-local, multicast, `0.0.0.0`).
 */
export function networkScope(ip: string): NetworkScope | null {
  const octets = parseIpv4(ip)
  if (!octets) return null
  const [a, b] = octets
  if (a === 0 || a === 127 || a >= 224 || (a === 169 && b === 254)) return null
  return isPrivateHost(ip) ? 'network' : 'internet'
}

/**
 * The network address to offer when apps are named for the server's own
 * computer only. The address in the browser's bar comes first: it is known
 * to work from here. `lanIp`, what the server says of itself, is for a
 * console opened by name.
 *
 * `null` when apps already have a name others can use, or when no address is
 * known.
 */
export function networkAddress({
  previewDomain,
  browserHost,
  lanIp,
}: {
  previewDomain: string | null | undefined
  browserHost: string
  lanIp?: string | null
}): NetworkAddress | null {
  if (!previewDomain || !isLocalOnlyAddress(previewDomain)) return null
  for (const ip of [browserHost, lanIp]) {
    const scope = ip ? networkScope(ip) : null
    if (ip && scope)
      return { domain: `${ip.replace(/\./g, '-')}.${WILDCARD_DNS}`, ip, scope }
  }
  return null
}

/** Who can open the apps once they are named under the address. */
export function networkScopeNote(address: NetworkAddress): string {
  return address.scope === 'network'
    ? 'for anyone on your network'
    : 'for anyone on the internet'
}

/** The line for a computer's hosts file that makes a name open there. */
export function hostsFileLine(url: string, ip: string): string | null {
  try {
    return `${ip} ${new URL(url).hostname}`
  } catch {
    return null
  }
}

/** Services that answer a name with the IP written in it. */
const IP_NAME_SERVICES = [WILDCARD_DNS, 'nip.io', 'traefik.me']

/** Four numbers from 0 to 255, all joined by dots or all by dashes. */
const WRITTEN_IP =
  /(?:^|[.-])((?:25[0-5]|2[0-4]\d|[01]?\d?\d)([.-])(?:(?:25[0-5]|2[0-4]\d|[01]?\d?\d)\2){2}(?:25[0-5]|2[0-4]\d|[01]?\d?\d))(?=[.-]|$)/

/**
 * The IP a name of such a service resolves to (`app.192-168-1-20.sslip.io`),
 * and the service. They read the leftmost numbers, whatever the name was
 * written for. Mirrors `names_inside_address` in the server's settings.
 */
export function wildcardDnsName(
  url: string
): { ip: string; service: string } | null {
  let host: string
  try {
    host = new URL(url).hostname
  } catch {
    return null
  }
  const service = IP_NAME_SERVICES.find((name) => host.endsWith(`.${name}`))
  if (!service) return null
  const written = WRITTEN_IP.exec(host.slice(0, -service.length - 1))?.[1]
  return written ? { ip: written.replace(/-/g, '.'), service } : null
}

/** The IP of {@link wildcardDnsName}. */
export function wildcardDnsIp(url: string): string | null {
  return wildcardDnsName(url)?.ip ?? null
}
