// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  addressNeedsSetting,
  externalUrlSchema,
  namesThisMachine,
  showsReachBanner,
  suggestedExternalUrl,
} from './control-plane-reach'

test('the banner is for an open alarm, away from the settings page', () => {
  const affected = { state: 'not_reachable' as const, alarm_id: 7 }
  expect(showsReachBanner(affected, '/projects')).toBe(true)
  expect(showsReachBanner(affected, '/settings')).toBe(false)
  // Nothing is deployed yet: a setup step, not an outage.
  expect(
    showsReachBanner({ state: 'not_reachable', alarm_id: null }, '/projects')
  ).toBe(false)
  expect(showsReachBanner({ state: 'reachable', alarm_id: null }, '/')).toBe(
    false
  )
  expect(showsReachBanner({ state: 'unknown', alarm_id: null }, '/')).toBe(
    false
  )
  expect(showsReachBanner(undefined, '/')).toBe(false)
})

test('only a problem with the address asks for the external URL', () => {
  expect(
    addressNeedsSetting({ state: 'not_reachable', cause: 'address' })
  ).toBe(true)
  expect(
    addressNeedsSetting({ state: 'not_reachable', cause: 'connection' })
  ).toBe(false)
  expect(addressNeedsSetting({ state: 'unknown', cause: null })).toBe(false)
  expect(addressNeedsSetting(undefined)).toBe(false)
})

test('names for this machine are recognised, and look-alikes are not', () => {
  for (const host of [
    'localhost',
    'LOCALHOST',
    'app.localhost',
    'localho.st',
    'console.localho.st',
    '127.0.0.1',
    '127.9.9.9',
    '[::1]',
    '0.0.0.0',
  ]) {
    expect(namesThisMachine(host)).toBe(true)
  }
  for (const host of [
    'localhost.example.com',
    'notlocalho.st',
    '10.0.0.5',
    'temps.example.com',
    '203-0-113-42.sslip.io',
    'app.192.168.1.20.nip.io',
    // Two different addresses in one name: the live check decides.
    '192-168-1-20.127-0-0-1.sslip.io',
    '127.0-0.1.sslip.io',
  ]) {
    expect(namesThisMachine(host)).toBe(false)
  }
  for (const host of [
    '127-0-0-1.sslip.io',
    'app.127-0-0-1.sslip.io',
    'app-127-0-0-1.sslip.io',
    '127.0.0.1.nip.io',
    '0-0-0-0.sslip.io',
  ]) {
    expect(namesThisMachine(host)).toBe(true)
  }
})

test('the console address is offered unless it names this machine', () => {
  expect(suggestedExternalUrl('https://temps.example.com')).toBe(
    'https://temps.example.com'
  )
  expect(suggestedExternalUrl('http://192.168.1.20:8080')).toBe(
    'http://192.168.1.20:8080'
  )
  expect(suggestedExternalUrl('http://localhost:3000')).toBe('')
  expect(suggestedExternalUrl('http://console.localho.st')).toBe('')
  expect(suggestedExternalUrl(undefined)).toBe('')
  expect(suggestedExternalUrl('not a url')).toBe('')
})

test('the inline form refuses what a container could not use', () => {
  const message = (value: string) => {
    const result = externalUrlSchema.safeParse({ external_url: value })
    return result.success ? null : result.error.issues[0]?.message
  }
  expect(message('https://temps.example.com')).toBeNull()
  expect(message(' http://192.168.1.20:8080 ')).toBeNull()
  expect(message('')).toBe('Enter the address of this Temps instance')
  expect(message('temps.example.com')).toBe(
    'Must start with http:// or https://'
  )
  expect(message('https://temps.example.com/?a=1')).toBe(
    'Must not contain # or ? characters'
  )
  expect(message('http://localhost:8080')).toContain(
    'Inside a container this name is the container itself'
  )
})
