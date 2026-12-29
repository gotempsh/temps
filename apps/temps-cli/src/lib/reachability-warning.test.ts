// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  environmentReachLabel,
  extentLabel,
  isOnServerComputer,
  primaryEnvironmentUrl,
  primaryExtentNote,
  reachabilityWarningLines,
} from './reachability-warning'

describe('reachabilityWarningLines', () => {
  test('matches the block the server writes to the deploy log', () => {
    expect(
      reachabilityWarningLines({
        environment_id: 4,
        environment: 'production',
        headline: 'Deployed, but nobody can reach production yet',
        reason: 'app-production.localho.st only resolves on this machine.',
        fixes: [
          {
            kind: 'preview_domain',
            label: 'Set a wildcard preview domain in Settings → Platform',
            href: '/settings#preview-domain',
          },
          {
            kind: 'worker_ingress',
            label: 'Let a worker take public traffic',
            command: 'temps agent ingress delegated',
          },
        ],
      }),
    ).toEqual([
      '⚠ Deployed, but nobody can reach production yet:',
      '  app-production.localho.st only resolves on this machine.',
      '  Make it reachable:',
      '    • set a wildcard preview domain in Settings → Platform',
      '    • or let a worker take public traffic: temps agent ingress delegated',
    ])
  })
})

describe('primaryEnvironmentUrl', () => {
  test('prefers the primary address the server names', () => {
    expect(
      primaryEnvironmentUrl({
        domains: ['http://app.localho.st', 'https://shop.example.com'],
        primary_url: 'https://shop.example.com',
      }),
    ).toBe('https://shop.example.com')
  })

  test('falls back to the first domain, adding a scheme to a bare host', () => {
    expect(primaryEnvironmentUrl({ domains: ['shop.example.com'] })).toBe(
      'https://shop.example.com',
    )
  })

  test('has no link when nobody can reach the environment', () => {
    expect(
      primaryEnvironmentUrl({
        domains: ['http://app.localho.st'],
        no_address_reason: 'only resolves on this machine',
      }),
    ).toBeNull()
  })
})

describe('how far an address reaches', () => {
  test('an address on the network is reachable, and said not to be public', () => {
    expect(primaryExtentNote({ primary_extent: 'network' }, 'https://temps.example.com')).toBe(
      'Reachable on your network, not from the internet',
    )
    // Nothing to add to a public link, or to one an older server names.
    expect(primaryExtentNote({ primary_extent: 'internet' }, 'http://localhost:3000')).toBeNull()
    expect(primaryExtentNote({}, 'http://localhost:3000')).toBeNull()
  })

  test("the server's own computer is not said to be this one", () => {
    const local = { primary_extent: 'this_computer' as const }
    // Here, or at the other end of an SSH tunnel: true of both.
    expect(primaryExtentNote(local, 'http://localhost:3000')).toBe(
      'Reachable on the computer Temps runs on',
    )
    expect(primaryExtentNote(local, 'http://192.168.1.20:3000')).toBe(
      'Reachable on the server only. This computer was not checked',
    )
    for (const url of ['http://127.0.0.1:3000', 'http://[::1]:3000', 'http://temps.localho.st'])
      expect(isOnServerComputer(url)).toBe(true)
    for (const url of ['https://notlocalho.st', 'https://localhost.example.com', 'nonsense'])
      expect(isOnServerComputer(url)).toBe(false)
  })

  test('an environment says its best address, and an outage before what still works', () => {
    const lan = { state: 'unknown', extent: 'network' as const }
    const web = { state: 'reachable', extent: 'internet' as const }
    expect(environmentReachLabel([lan, web], false)).toBe('Reachable')
    expect(environmentReachLabel([lan], false)).toBe(extentLabel('network', false))
    expect(
      environmentReachLabel([{ ...lan, lost_internet_at: '2026-12-01T00:00:00Z' }], false),
    ).toBe(
      'Not reachable from the internet any more. Reachable on your network, not from the internet',
    )
    expect(
      environmentReachLabel([web, { ...lan, lost_internet_at: '2026-12-01T00:00:00Z' }], false),
    ).toBe('Reachable, but one of its addresses is no longer open from the internet')
    expect(environmentReachLabel([{ state: 'not_reachable' }], false)).toBe('Not reachable')
    expect(environmentReachLabel([{ state: 'unknown' }], false)).toBeNull()
    expect(environmentReachLabel([], false)).toBeNull()
  })
})
