// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, test } from 'bun:test'
import { bindScope, isIpAddress } from './vault-agent-proxy-address'

test('bind addresses: IPv4 and IPv6 literals pass, host names and ports do not', () => {
  for (const ok of [
    '0.0.0.0',
    '127.0.0.1',
    '10.0.0.5',
    '::',
    '::1',
    'fd00::5',
    '::ffff:192.0.2.1',
  ]) {
    expect(isIpAddress(ok)).toBe(true)
  }
  for (const bad of [
    '',
    'localhost',
    '1.2.3',
    '1.2.3.4:80',
    '01.2.3.4',
    '[::1]',
    ':::',
    '::ffff:192.0.2.256',
  ]) {
    expect(isIpAddress(bad)).toBe(false)
  }
  expect(bindScope('0.0.0.0')).toBe('every IPv4 network interface')
  expect(bindScope('::')).toBe('every network interface')
  expect(bindScope('0:0:0:0:0:0:0:0')).toBe('every network interface')
  expect(bindScope('0::0')).toBe('every network interface')
  expect(bindScope('::1')).toBe('address ::1 only')
  expect(bindScope('10.0.0.5')).toBe('address 10.0.0.5 only')
})
