// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  addressRecordPlanLine,
  domainTimestamp,
  findDomainByName,
  wildcardBaseDomain,
  isProvisionedStatus,
} from './index.js'
import type { AddressRecordPlan, DomainResponse } from '../../api/types.gen.js'

function domain(overrides: Partial<DomainResponse>): DomainResponse {
  return {
    id: 1,
    domain: 'example.com',
    status: 'active',
    is_wildcard: false,
    verification_method: 'http-01',
    ...overrides,
  } as DomainResponse
}

describe('findDomainByName', () => {
  test('finds the id of a domain by exact name match', () => {
    const domains = [domain({ id: 1, domain: 'a.com' }), domain({ id: 2, domain: 'b.com' })]
    expect(findDomainByName(domains, 'b.com')).toBe(2)
  })

  test('returns null when no domain matches', () => {
    const domains = [domain({ id: 1, domain: 'a.com' })]
    expect(findDomainByName(domains, 'missing.com')).toBeNull()
  })

  test('returns null for an empty list', () => {
    expect(findDomainByName([], 'a.com')).toBeNull()
  })

  test('is case-sensitive, not a fuzzy match', () => {
    // `domains ssl`/`domains status` resolve id by name before querying
    // status — a loose match here would silently target the wrong domain.
    const domains = [domain({ id: 1, domain: 'Example.com' })]
    expect(findDomainByName(domains, 'example.com')).toBeNull()
  })
})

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
