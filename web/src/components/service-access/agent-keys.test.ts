// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, test } from 'bun:test'
import {
  agentKeyDateAllowed,
  agentKeyExpiryFromPreset,
  agentKeyMaxDate,
  agentKeyStatus,
  proxyReady,
} from './agent-keys'

const now = new Date('2026-03-01T12:00:00Z')
const DAY = 24 * 60 * 60 * 1000

test('a preset stays inside the server bound even with a clock a little ahead', () => {
  const sent = Date.parse(agentKeyExpiryFromPreset('90d', now))
  expect(sent).toBeLessThan(now.getTime() + 90 * DAY)
  expect(sent).toBeGreaterThan(now.getTime() + 90 * DAY - 10 * 60 * 1000)
  expect(Date.parse(agentKeyExpiryFromPreset('7d', now))).toBeLessThan(
    now.getTime() + 7 * DAY
  )
})

test('a custom date is allowed from tomorrow to 90 days out', () => {
  expect(agentKeyMaxDate(now)).toBe('2026-05-30')
  // 00:00 UTC of the last allowed day is never past now + 90 days.
  expect(Date.parse('2026-05-30T00:00:00Z')).toBeLessThanOrEqual(
    now.getTime() + 90 * DAY
  )
  expect(agentKeyDateAllowed('2026-05-30', '2026-03-02', now)).toBe(true)
  expect(agentKeyDateAllowed('2026-05-31', '2026-03-02', now)).toBe(false)
  expect(agentKeyDateAllowed('2026-03-01', '2026-03-02', now)).toBe(false)
  expect(agentKeyDateAllowed('', '2026-03-02', now)).toBe(false)
})

test('a key reads revoked, expired or active', () => {
  const at = now.getTime()
  expect(
    agentKeyStatus({ active: false, expires_at: '2026-01-01T00:00:00Z' }, at)
  ).toEqual({ tone: 'idle', label: 'Revoked' })
  expect(
    agentKeyStatus({ active: true, expires_at: '2026-03-01T11:59:59Z' }, at)
  ).toEqual({ tone: 'error', label: 'Expired' })
  expect(
    agentKeyStatus({ active: true, expires_at: '2026-04-01T00:00:00Z' }, at)
  ).toEqual({ tone: 'ok', label: 'Active' })
})

test('the proxy is ready only when on, listening and without a reason', () => {
  const base = {
    port: 7443,
    bind_address: '0.0.0.0',
    public_host: '',
    effective_host: 'temps.test',
  }
  expect(proxyReady(undefined)).toBe(false)
  expect(proxyReady({ ...base, enabled: true, listening: true })).toBe(true)
  expect(
    proxyReady({
      ...base,
      enabled: false,
      listening: false,
      reason: 'The agent proxy is off',
    })
  ).toBe(false)
  expect(
    proxyReady({
      ...base,
      enabled: true,
      listening: false,
      reason: 'The listener is starting.',
    })
  ).toBe(false)
})
