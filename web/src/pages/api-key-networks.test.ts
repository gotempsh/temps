// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  MAX_ALLOWED_NETWORKS,
  isNetwork,
  networksForUpdate,
  networksSummary,
  networksText,
  parseAllowedNetworks,
} from './api-key-networks'

test('addresses and CIDRs of both families are networks', () => {
  for (const entry of [
    '203.0.113.7',
    '203.0.113.0/24',
    '0.0.0.0/0',
    '2001:db8::/32',
    '2001:db8::1',
    '::1',
    '::/0',
    '2001:0db8:0000:0000:0000:0000:0000:0001/128',
    '::ffff:192.0.2.1',
  ]) {
    expect(isNetwork(entry), entry).toBe(true)
  }
})

test('names, bad octets and bad prefixes are not networks', () => {
  for (const entry of [
    'office',
    'example.com',
    '203.0.113',
    '203.0.113.256',
    '203.0.113.0/33',
    '203.0.113.0/',
    '2001:db8::/129',
    '2001:db8:::1',
    '1:2:3:4:5:6:7:8:9',
    '12345::1',
    '',
  ]) {
    expect(isNetwork(entry), entry).toBe(false)
  }
})

test('the field splits on lines, commas and spaces and drops repeats', () => {
  const parsed = parseAllowedNetworks(
    '203.0.113.0/24, 2001:db8::/32\n\n198.51.100.4 203.0.113.0/24'
  )
  expect(parsed.entries).toEqual([
    '203.0.113.0/24',
    '2001:db8::/32',
    '198.51.100.4',
  ])
  expect(parsed.error).toBeNull()
})

test('an empty field is an empty list, not an error', () => {
  expect(parseAllowedNetworks('  \n ')).toEqual({
    entries: [],
    invalid: [],
    error: null,
  })
})

test('a typo is named before anything is sent', () => {
  const parsed = parseAllowedNetworks('203.0.113.0/24\nthe-office')
  expect(parsed.invalid).toEqual(['the-office'])
  expect(parsed.error).toBe('Not an IP address or CIDR: the-office')
})

test('more networks than the server stores is refused here too', () => {
  const many = Array.from(
    { length: MAX_ALLOWED_NETWORKS + 1 },
    (_, n) => `10.0.${n}.0/24`
  ).join('\n')
  expect(parseAllowedNetworks(many).error).toBe(
    'A key lists at most 32 networks'
  )
})

test('saving without touching the list sends nothing', () => {
  const stored = ['198.51.100.4/32', '203.0.113.0/24']
  expect(networksForUpdate(networksText(stored), stored)).toBeUndefined()
  expect(networksForUpdate('', null)).toBeUndefined()
})

test('a changed list is sent, and an emptied one removes the restriction', () => {
  const stored = ['203.0.113.0/24']
  expect(networksForUpdate('198.51.100.0/24', stored)).toEqual([
    '198.51.100.0/24',
  ])
  expect(networksForUpdate('', stored)).toEqual([])
})

test('a key without a list reads as usable from any address', () => {
  expect(networksSummary(null)).toBe('Any address')
  expect(networksSummary([])).toBe('Any address')
  expect(networksSummary(['203.0.113.0/24', '2001:db8::/32'])).toBe(
    '203.0.113.0/24, 2001:db8::/32'
  )
})
