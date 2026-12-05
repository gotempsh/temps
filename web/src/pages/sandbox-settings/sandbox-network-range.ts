// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The range sandbox networks get their subnets from
 * (`agent_sandbox.network_pool_cidr` and `network_pool_prefix_len`). The
 * server checks the same rules (`SubnetPool::new`) and is the authority; this
 * says what is wrong before the save, and how many sandbox networks the range
 * holds.
 */

export const DEFAULT_NETWORK_RANGE = '10.204.0.0/14'
export const DEFAULT_BLOCK_PREFIX = 27
export const BLOCK_PREFIX_RANGE = { min: 16, max: 29 } as const

const PRIVATE_RANGES: Array<[number, number]> = [
  [ipv4(10, 0, 0, 0), 8],
  [ipv4(172, 16, 0, 0), 12],
  [ipv4(192, 168, 0, 0), 16],
]

function ipv4(a: number, b: number, c: number, d: number): number {
  return ((a << 24) >>> 0) + (b << 16) + (c << 8) + d
}

function mask(prefix: number): number {
  return prefix === 0 ? 0 : (0xffffffff << (32 - prefix)) >>> 0
}

function parseCidr(value: string): { address: number; prefix: number } | null {
  const match = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})\/(\d{1,2})$/.exec(
    value.trim()
  )
  if (!match) return null
  const octets = match.slice(1, 5).map(Number)
  const prefix = Number(match[5])
  if (octets.some((octet) => octet > 255) || prefix > 32) return null
  const [a, b, c, d] = octets as [number, number, number, number]
  return { address: ipv4(a, b, c, d), prefix }
}

export type NetworkRangeResult =
  | {
      ok: true
      cidr: string | null
      prefixLen: number | null
      networks: number
    }
  | { ok: false; message: string }

/**
 * Check the range and block size as typed. Empty means the built-in value,
 * saved as `null`.
 */
export function validateNetworkRange(
  cidr: string,
  prefixLen: number | undefined
): NetworkRangeResult {
  const range = cidr.trim() || DEFAULT_NETWORK_RANGE
  const block = prefixLen ?? DEFAULT_BLOCK_PREFIX
  const parsed = parseCidr(range)
  if (!parsed) {
    return {
      ok: false,
      message: `Sandbox network range: "${range}" is not an IPv4 range such as ${DEFAULT_NETWORK_RANGE}`,
    }
  }
  if ((parsed.address & mask(parsed.prefix)) >>> 0 !== parsed.address) {
    return {
      ok: false,
      message: `Sandbox network range: give the range by its network address`,
    }
  }
  const isPrivate = PRIVATE_RANGES.some(
    ([base, prefix]) =>
      parsed.prefix >= prefix && (parsed.address & mask(prefix)) >>> 0 === base
  )
  if (!isPrivate) {
    return {
      ok: false,
      message:
        'Sandbox network range: must be inside 10.0.0.0/8, 172.16.0.0/12 or 192.168.0.0/16',
    }
  }
  if (
    !Number.isInteger(block) ||
    block < BLOCK_PREFIX_RANGE.min ||
    block > BLOCK_PREFIX_RANGE.max
  ) {
    return {
      ok: false,
      message: `Block size: must be between /${BLOCK_PREFIX_RANGE.min} and /${BLOCK_PREFIX_RANGE.max}`,
    }
  }
  if (block < parsed.prefix) {
    return {
      ok: false,
      message: `Block size: a /${block} block does not fit in a /${parsed.prefix} range`,
    }
  }
  return {
    ok: true,
    cidr: cidr.trim() || null,
    prefixLen: prefixLen ?? null,
    networks: 2 ** (block - parsed.prefix),
  }
}

/** "8192 sandbox networks of 29 addresses each", or why the range is unusable. */
export function networkRangeSummary(
  cidr: string,
  prefixLen: number | undefined
): string {
  const result = validateNetworkRange(cidr, prefixLen)
  if (!result.ok) return result.message
  const block = prefixLen ?? DEFAULT_BLOCK_PREFIX
  const usable = 2 ** (32 - block) - 3
  return `${result.networks.toLocaleString('en-US')} sandbox networks of ${usable} addresses each`
}
