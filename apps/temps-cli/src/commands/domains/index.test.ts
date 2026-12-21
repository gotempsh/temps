// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  addressRecordPlanLine,
  domainTimestamp,
  wildcardBaseDomain,
  isProvisionedStatus,
  pendingProvisionHint,
  removeTarget,
  storedDomainName,
} from './index.js'
import type { AddressRecordPlan } from '../../api/types.gen.js'

describe('wildcardBaseDomain', () => {
  test('strips the wildcard prefix', () => {
    expect(wildcardBaseDomain('*.example.com')).toBe('example.com')
  })

  test('leaves a non-wildcard domain untouched', () => {
    expect(wildcardBaseDomain('example.com')).toBe('example.com')
  })

  test('only strips a leading wildcard, not one that appears elsewhere', () => {
    expect(wildcardBaseDomain('sub.*.example.com')).toBe('sub.*.example.com')
  })
})

describe('storedDomainName', () => {
  test('follow-up commands use the name the server stored, not the submitted spelling', () => {
    expect(storedDomainName('App.Example.TEST.', { domain: 'app.example.test' })).toBe('app.example.test')
    expect(storedDomainName('*.Example.TEST', { domain: '*.example.test' })).toBe('*.example.test')
  })

  test('falls back to the submitted name when the response carries none', () => {
    expect(storedDomainName('app.example.test', undefined)).toBe('app.example.test')
    expect(storedDomainName('app.example.test', { domain: '' })).toBe('app.example.test')
  })
})

describe('isProvisionedStatus', () => {
  test('treats active and provisioned as success', () => {
    expect(isProvisionedStatus('active')).toBe(true)
    expect(isProvisionedStatus('provisioned')).toBe(true)
  })

  test('treats every other status as not provisioned', () => {
    expect(isProvisionedStatus('pending')).toBe(false)
    expect(isProvisionedStatus('failed')).toBe(false)
    expect(isProvisionedStatus('')).toBe(false)
  })

  test('is case-sensitive', () => {
    expect(isProvisionedStatus('Active')).toBe(false)
  })
})

describe('domainTimestamp', () => {
  test('reads API timestamps as ISO 8601', () => {
    expect(domainTimestamp('2026-12-03T06:07:15Z').toISOString()).toBe('2026-12-03T06:07:15.000Z')
  })
})

describe('addressRecordPlanLine', () => {
  const ready: AddressRecordPlan = {
    domain_id: 55,
    name: 'app.example.com',
    record_type: 'A',
    value: '203.0.113.10',
    availability: 'ready',
    provider: { id: 7, name: 'Cloudflare', provider_type: 'cloudflare' },
    zone: 'example.com',
    record_scope: [],
    proxy: { supported: true, default_proxied: false },
  }

  test('a ready plan names the provider, record and zone', () => {
    expect(addressRecordPlanLine(ready)).toBe(
      'Cloudflare can create A app.example.com → 203.0.113.10 in zone example.com.',
    )
  })

  test('a blocked plan gives the server\'s reason', () => {
    const reason =
      "DNS provider 'Cloudflare' may only manage records under apps.example.com; refusing to create 'evilapps.example.com' in zone example.com."
    expect(
      addressRecordPlanLine({ ...ready, availability: 'outside_scope', reason, name: 'evilapps.example.com' }),
    ).toBe(reason)
  })

  test('a blocked plan without a reason still names why', () => {
    expect(addressRecordPlanLine({ ...ready, availability: 'no_provider', provider: null, zone: null })).toContain(
      'no_provider',
    )
  })
})

describe('pendingProvisionHint', () => {
  test('an HTTP-01 challenge points at finalizing its order, not at DNS', () => {
    const hint = pendingProvisionHint('app.example.com', 0)
    expect(hint).toContain('app.example.com')
    expect(hint).toContain('temps domains orders finalize --domain-id')
    expect(hint).not.toContain('DNS')
  })

  test('a challenge with TXT records points at DNS', () => {
    const hint = pendingProvisionHint('app.example.com', 2)
    expect(hint).toContain('DNS records')
    expect(hint).not.toContain('finalize')
  })
})

describe('removeTarget', () => {
  test('an id removes that row, a duplicate included', () => {
    expect(removeTarget({ id: '13' })).toEqual({ kind: 'id', id: 13 })
  })

  test('a name removes the live domain of that name', () => {
    expect(removeTarget({ domain: ' app.example.test ' })).toEqual({
      kind: 'name',
      domain: 'app.example.test',
    })
  })

  test('exactly one of --domain and --id, and an id is a positive whole number', () => {
    expect(() => removeTarget({})).toThrow('Pass --domain <name> or --id <id>')
    expect(() => removeTarget({ domain: 'a.example.test', id: '1' })).toThrow('not both')
    for (const id of ['0', '-1', '1.5', 'abc', '99999999999999999999']) {
      expect(() => removeTarget({ id })).toThrow('--id must be a positive whole number')
    }
  })
})
