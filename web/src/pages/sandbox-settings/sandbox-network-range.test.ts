// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  networkRangeSummary,
  validateNetworkRange,
} from './sandbox-network-range'

describe('validateNetworkRange', () => {
  test('empty boxes save as null and mean the built-in range', () => {
    expect(validateNetworkRange('', undefined)).toEqual({
      ok: true,
      cidr: null,
      prefixLen: null,
      networks: 8192,
    })
  })

  test('a custom private range is saved as typed', () => {
    expect(validateNetworkRange(' 172.30.0.0/16 ', 28)).toEqual({
      ok: true,
      cidr: '172.30.0.0/16',
      prefixLen: 28,
      networks: 4096,
    })
  })

  test.each([
    ['8.8.0.0/16', undefined, 'must be inside'],
    ['10.204.0.1/14', undefined, 'network address'],
    ['10.204.0.0', undefined, 'not an IPv4 range'],
    ['300.0.0.0/8', undefined, 'not an IPv4 range'],
    ['', 30, 'between /16 and /29'],
    ['', 12, 'between /16 and /29'],
    ['10.204.0.0/24', 20, 'does not fit'],
  ])('%s with /%s blocks is refused', (cidr, prefix, reason) => {
    const result = validateNetworkRange(cidr, prefix)
    expect(result.ok).toBe(false)
    if (!result.ok) expect(result.message).toContain(reason)
  })
})

describe('networkRangeSummary', () => {
  test('says how many networks the range holds', () => {
    expect(networkRangeSummary('', undefined)).toBe(
      '8,192 sandbox networks of 29 addresses each'
    )
    expect(networkRangeSummary('192.168.64.0/20', 29)).toBe(
      '512 sandbox networks of 5 addresses each'
    )
  })
})
