// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  MAX_LINK_QUERY_LENGTH,
  buildApiKeyLinkQuery,
  emptyPrefill,
  expiryFromPreset,
  hasIgnored,
  highRiskGrants,
  parseApiKeyLink,
  type ApiKeyLinkPrefill,
} from './api-key-link'

const CATALOG = {
  permissions: [
    { name: 'projects:read' },
    { name: 'projects:write' },
    { name: 'deployments:read' },
    { name: 'deployments:delete' },
    { name: 'system:admin' },
  ],
  roles: [
    {
      name: 'admin',
      permissions: [
        'projects:read',
        'projects:write',
        'deployments:read',
        'deployments:delete',
        'system:admin',
      ],
    },
    { name: 'reader', permissions: ['projects:read', 'deployments:read'] },
  ],
}

/** A `reader` holds only read permissions. */
const READER_CEILING = new Set(['projects:read', 'deployments:read'])

interface Case {
  title: string
  search: string
  ceiling?: ReadonlySet<string>
  expect: (prefill: ApiKeyLinkPrefill) => void
}

const cases: Case[] = [
  {
    title: 'a valid link fills every field',
    search:
      '?name=ci-runner-1&expires_in=30d&scope=project:7&environment=9&access=custom&permissions=projects:read,deployments:read',
    expect: (p) => {
      expect(p.fromLink).toBe(true)
      expect(p.name).toBe('ci-runner-1')
      expect(p.expiresIn).toBe('30d')
      expect(p.scope).toEqual({
        kind: 'project',
        projectId: 7,
        environmentId: 9,
      })
      expect(p.access).toEqual({ kind: 'custom' })
      expect(p.permissions).toEqual(['projects:read', 'deployments:read'])
      expect(hasIgnored(p.ignored)).toBe(false)
    },
  },
  {
    title: 'access=full asks for the admin role',
    search: '?access=full&scope=account',
    expect: (p) => {
      expect(p.access).toEqual({ kind: 'role', role: 'admin' })
      expect(p.scope).toEqual({ kind: 'account' })
    },
  },
  {
    title: 'the older role= parameter still selects a role',
    search: '?role=reader',
    expect: (p) => expect(p.access).toEqual({ kind: 'role', role: 'reader' }),
  },
  {
    title: 'an unknown permission is dropped and reported',
    search: '?permissions=projects:read,projects:destroy_everything',
    expect: (p) => {
      expect(p.permissions).toEqual(['projects:read'])
      expect(p.ignored.unknownPermissions).toEqual([
        'projects:destroy_everything',
      ])
      expect(hasIgnored(p.ignored)).toBe(true)
    },
  },
  {
    title: 'duplicates are kept once, from repeated or listed values',
    search:
      '?permissions=projects:read,projects:read&permissions=projects:read, deployments:read',
    expect: (p) => {
      expect(p.permissions).toEqual(['projects:read', 'deployments:read'])
      expect(hasIgnored(p.ignored)).toBe(false)
    },
  },
  {
    title:
      'a permission the user does not hold is not selected and is reported',
    search: '?permissions=projects:read,projects:write',
    ceiling: READER_CEILING,
    expect: (p) => {
      expect(p.permissions).toEqual(['projects:read'])
      expect(p.ignored.notHeldPermissions).toEqual(['projects:write'])
    },
  },
  {
    title: 'a role the user cannot grant is not selected and is reported',
    search: '?access=full',
    ceiling: READER_CEILING,
    expect: (p) => {
      expect(p.access).toBeNull()
      expect(p.ignored.role).toBe('full')
    },
  },
  {
    title: 'permissions alongside a role are ignored: the role carries its own',
    search: '?access=reader&permissions=projects:write',
    expect: (p) => {
      expect(p.access).toEqual({ kind: 'role', role: 'reader' })
      expect(p.permissions).toEqual([])
      expect(p.ignored.permissionsWithRole).toBe(true)
    },
  },
  {
    title: 'markup in the name stays text, without control characters',
    search: `?name=${encodeURIComponent('<img src=x onerror=alert(1)>\u0000‮')}`,
    expect: (p) => {
      expect(p.name).toBe('<img src=x onerror=alert(1)>')
    },
  },
  {
    title:
      'markup in a permission is reported as unknown, cut to a safe length',
    search: `?permissions=${encodeURIComponent(`<script>${'x'.repeat(200)}</script>`)}`,
    expect: (p) => {
      expect(p.permissions).toEqual([])
      expect(p.ignored.unknownPermissions).toHaveLength(1)
      expect(Array.from(p.ignored.unknownPermissions[0]).length).toBe(61)
    },
  },
  {
    title: 'a name longer than the server accepts is cut and reported',
    search: `?name=${'n'.repeat(300)}`,
    expect: (p) => {
      expect(p.name).toHaveLength(255)
      expect(p.ignored.nameCut).toBe(true)
    },
  },
  {
    title: 'an oversized query string is ignored as a whole',
    search: `?name=ci&permissions=${'projects:read,'.repeat(MAX_LINK_QUERY_LENGTH)}`,
    expect: (p) => {
      expect(p.ignored.tooLong).toBe(true)
      expect(p.name).toBe('')
      expect(p.permissions).toEqual([])
      expect(p.access).toBeNull()
    },
  },
  {
    title: 'malformed percent-encoding degrades instead of throwing',
    search: '?name=%E0%A4%A&scope=%ZZ&expires_in=%',
    expect: (p) => {
      expect(p).toEqual({
        ...emptyPrefill(),
        fromLink: true,
        ignored: { ...emptyPrefill().ignored, malformed: true },
      })
    },
  },
  {
    title: 'one garbled parameter keeps the well-formed ones from applying too',
    search: '?name=ci&expires_in=1d&access=reader&scope=%ZZ',
    expect: (p) => {
      expect(p.ignored.malformed).toBe(true)
      expect(p.name).toBe('')
      expect(p.expiresIn).toBeNull()
      expect(p.access).toBeNull()
      expect(p.scope).toBeNull()
    },
  },
  {
    title: 'an escape that is valid hex but not UTF-8 is garbled',
    search: '?name=%FF',
    expect: (p) => {
      expect(p.ignored.malformed).toBe(true)
      expect(p.name).toBe('')
    },
  },
  {
    title: 'well-formed escapes and + still decode',
    search: '?name=ci+runner%201',
    expect: (p) => {
      expect(p.ignored.malformed).toBe(false)
      expect(p.name).toBe('ci runner 1')
    },
  },
  {
    title: 'expiry outside the closed set is reported; keys always expire',
    search: '?expires_in=never',
    expect: (p) => {
      expect(p.expiresIn).toBeNull()
      expect(p.ignored.invalid).toEqual([
        { param: 'expires_in', reason: 'API keys always expire' },
      ])
    },
  },
  {
    title: 'a malformed or out-of-range scope is reported',
    search: '?scope=project:99999999999&environment=abc',
    expect: (p) => {
      expect(p.scope).toBeNull()
      expect(p.ignored.invalid[0].param).toBe('scope')
    },
  },
  {
    title: 'a link with no configuration is an untouched default form',
    search: '?returnTo=/setup/ai',
    expect: (p) => expect(p).toEqual(emptyPrefill()),
  },
]

describe('parseApiKeyLink', () => {
  for (const c of cases) {
    test(c.title, () => {
      c.expect(parseApiKeyLink(c.search, CATALOG, c.ceiling))
    })
  }
})

describe('buildApiKeyLinkQuery', () => {
  test('round-trips through the parser', () => {
    const query = buildApiKeyLinkQuery({
      name: 'ci runner',
      expiresIn: '90d',
      scope: { kind: 'project', projectId: 7, environmentId: 9 },
      access: { kind: 'custom' },
      permissions: ['projects:read', 'deployments:read'],
      networks: [],
    })
    expect(query).toBe(
      'name=ci%20runner&expires_in=90d&scope=project:7&environment=9&access=custom&permissions=deployments:read,projects:read'
    )
    const parsed = parseApiKeyLink(`?${query}`, CATALOG, undefined)
    expect(parsed.name).toBe('ci runner')
    expect(parsed.permissions.sort()).toEqual([
      'deployments:read',
      'projects:read',
    ])
  })

  test('leaves out an empty name and writes the admin role as full', () => {
    expect(
      buildApiKeyLinkQuery({
        name: '  ',
        expiresIn: null,
        scope: { kind: 'account' },
        access: { kind: 'role', role: 'admin' },
        permissions: ['projects:read'],
        networks: [],
      })
    ).toBe('scope=account&access=full')
  })

  test('keeps allowed networks, so a copied link never widens the key', () => {
    const query = buildApiKeyLinkQuery({
      name: 'ci',
      expiresIn: null,
      scope: { kind: 'account' },
      access: { kind: 'role', role: 'reader' },
      permissions: [],
      networks: ['203.0.113.0/24', '2001:db8::/32'],
    })
    expect(query).toBe(
      'name=ci&scope=account&access=reader&networks=203.0.113.0%2F24,2001:db8::%2F32'
    )
    const parsed = parseApiKeyLink(`?${query}`, CATALOG, undefined)
    expect(parsed.networks).toEqual(['203.0.113.0/24', '2001:db8::/32'])
    expect(hasIgnored(parsed.ignored)).toBe(false)
  })

  test('a link whose networks are not all valid keeps them for the user to fix, and says so', () => {
    const parsed = parseApiKeyLink(
      '?networks=203.0.113.0/24,office',
      CATALOG,
      undefined
    )
    expect(parsed.fromLink).toBe(true)
    // Not dropped: an empty list would make a key that works from anywhere.
    expect(parsed.networks).toEqual(['203.0.113.0/24', 'office'])
    expect(parsed.ignored.invalid).toEqual([
      {
        param: 'networks',
        reason:
          'not an IP address or CIDR: office; fix or clear Allowed networks to create the key',
      },
    ])
    const many = Array.from({ length: 33 }, (_, n) => `10.0.${n}.0/24`)
    const tooMany = parseApiKeyLink(
      `?networks=${many.join(',')}`,
      CATALOG,
      undefined
    )
    expect(tooMany.networks).toEqual(many)
    expect(tooMany.ignored.invalid[0].reason).toContain('at most 32')
  })
})

describe('highRiskGrants', () => {
  test('names administering roles and every non-read permission', () => {
    expect(
      highRiskGrants({ kind: 'role', role: 'admin' }, [
        'projects:read',
        'projects:write',
        'deployments:delete',
      ])
    ).toEqual({
      role: 'admin',
      permissions: ['deployments:delete', 'projects:write'],
    })
    expect(
      highRiskGrants({ kind: 'custom' }, ['projects:read', 'deployments:read'])
    ).toEqual({ role: null, permissions: [] })
  })
})

test('expiry presets count from now in UTC', () => {
  const now = new Date('2026-12-10T12:00:00.000Z')
  expect(expiryFromPreset('1d', now)).toBe('2026-12-11T12:00:00.000Z')
  expect(expiryFromPreset('30d', now)).toBe('2027-01-09T12:00:00.000Z')
  expect(expiryFromPreset('1y', now)).toBe('2027-12-10T12:00:00.000Z')
})
