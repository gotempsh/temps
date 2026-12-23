// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The listener's address when none was chosen: every IPv4 interface. */
export const DEFAULT_BIND_ADDRESS = '0.0.0.0'

/**
 * Whether `value` is an IPv4 or IPv6 address literal, without a port or
 * brackets. The server parses it again; this catches host names and ports
 * before anything is sent.
 */
export function isIpAddress(value: string): boolean {
  const ipv4 = value.split('.')
  // An IPv6 address may end in a dotted IPv4 one (::ffff:192.0.2.1).
  if (!value.includes(':') && ipv4.length === 4) {
    return ipv4.every(
      (part) => /^(0|[1-9]\d{0,2})$/.test(part) && Number(part) <= 255
    )
  }
  if (!value.includes(':') || !/^[0-9A-Fa-f:.]+$/.test(value)) return false
  try {
    // The URL parser validates IPv6 literals.
    return new URL(`http://[${value}]/`).hostname.length > 2
  } catch {
    return false
  }
}

/** Where the port opens, in words. */
export function bindScope(address: string): string {
  if (address === '0.0.0.0') return 'every IPv4 network interface'
  if (isIpAddress(address) && address.includes(':')) {
    // Compare the canonical form, so 0::0 reads like ::.
    if (new URL(`http://[${address}]/`).hostname === '[::]') {
      return 'every network interface'
    }
  }
  return `address ${address} only`
}
