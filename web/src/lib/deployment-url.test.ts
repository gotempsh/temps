// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { DeploymentResponse } from '@/api/client'
import {
  buildUrlEntries,
  displayUrl,
  opensOnServerOnly,
  resolvePrimaryUrl,
  resolveStableLink,
  resolveStableUrl,
} from './deployment-url'

type DeploymentOverrides = Omit<Partial<DeploymentResponse>, 'environment'> & {
  environment?: Partial<DeploymentResponse['environment']>
}

function deployment(overrides: DeploymentOverrides = {}): DeploymentResponse {
  const { environment, ...rest } = overrides
  return {
    created_at: '1970-01-01T00:00:00Z',
    environment_id: 2,
    id: 3,
    is_current: false,
    project_id: 2,
    status: 'completed',
    url: 'http://observability-starter-1.127.0.0.1.sslip.io',
    environment: {
      domains: [],
      id: 2,
      name: 'production',
      slug: 'production',
      ...environment,
    },
    ...rest,
  }
}

describe('resolvePrimaryUrl', () => {
  test('current deployment prefers the stable environment domain', () => {
    // Regression: the project header used to link to `deployment.url`, whose
    // slug-derived host (`{project}-{n}`) is ephemeral and, on a sslip.io
    // install, does not even resolve to the right IP.
    expect(
      resolvePrimaryUrl(
        deployment({
          is_current: true,
          environment: {
            domains: [
              'http://observability-starter-production.127.0.0.1.sslip.io',
            ],
          },
        })
      )
    ).toBe('http://observability-starter-production.127.0.0.1.sslip.io')
  })

  test('the first environment domain wins over the slug host', () => {
    expect(
      resolvePrimaryUrl(
        deployment({
          is_current: true,
          environment: { domains: ['https://app.example.com'] },
        })
      )
    ).toBe('https://app.example.com')
  })

  test('domains[0] is used, matching how the backend orders the array', () => {
    // `environment_links` (backend) orders custom and bound hostnames first and
    // the generated preview URL last, so a domain the operator configured is
    // what Visit opens. Pin that real shape.
    expect(
      resolvePrimaryUrl(
        deployment({
          is_current: true,
          environment: {
            domains: [
              'https://app.example.com',
              'http://myapp-production.127-0-0-1.sslip.io',
            ],
          },
        })
      )
    ).toBe('https://app.example.com')
  })

  test('superseded deployment keeps its own deployment-specific URL', () => {
    // Old builds are not served at the environment domain, so linking there
    // would silently show the user a different version than they asked for.
    expect(
      resolvePrimaryUrl(
        deployment({
          is_current: false,
          environment: {
            domains: [
              'http://observability-starter-production.127.0.0.1.sslip.io',
            ],
          },
        })
      )
    ).toBe('http://observability-starter-1.127.0.0.1.sslip.io')
  })

  test('current deployment without env domains falls back to its own URL', () => {
    expect(resolvePrimaryUrl(deployment({ is_current: true }))).toBe(
      'http://observability-starter-1.127.0.0.1.sslip.io'
    )
  })

  test('bare hostnames are normalized to absolute URLs', () => {
    expect(
      resolvePrimaryUrl(
        deployment({
          is_current: true,
          environment: { domains: ['app.example.com'] },
        })
      )
    ).toBe('https://app.example.com')
  })

  test('returns null when there is nothing to link to', () => {
    expect(resolvePrimaryUrl(deployment({ url: '' }))).toBeNull()
  })

  test('empty deployment URL still falls back to the environment domain', () => {
    expect(
      resolvePrimaryUrl(
        deployment({ url: '', environment: { domains: ['app.example.com'] } })
      )
    ).toBe('https://app.example.com')
  })

  // The result is rendered as a followable link and environment domains are
  // partly user-supplied (custom domains), so a non-http(s) scheme must never
  // reach the href. A `startsWith('http')` check passed several of these.
  const hostileDomains: string[] = [
    'javascript:alert(1)',
    'httpfoo://evil.com',
    '//evil.com',
    'data:text/html,<script>alert(1)</script>',
    'file:///etc/passwd',
    'vbscript:msgbox(1)',
    // The URL parser treats `\` as `/` for special schemes and ignores any
    // number of leading ones, so these resolve to origin evil.com once a
    // scheme is prefixed.
    '\\\\evil.com',
    '/\\evil.com',
    // Parses to origin evil.com without a base, but resolves base-relative in
    // a browser — the validated origin and the linked origin disagree.
    'https:evil.com',
    // The URL parser strips tab/LF/CR from anywhere in the input, so a leading
    // control character would otherwise carry a protocol-relative value past a
    // raw prefix check and still parse as `//evil.com`.
    `${String.fromCharCode(9)}//evil.com`,
    `${String.fromCharCode(10)}//evil.com`,
    `${String.fromCharCode(13)}//evil.com`,
    `${String.fromCharCode(0)}//evil.com`,
    `${String.fromCharCode(9)}/\\evil.com`,
    ` //evil.com`,
  ]
  for (const hostile of hostileDomains) {
    test(`rejects non-http(s) candidate ${hostile}`, () => {
      expect(
        resolvePrimaryUrl(
          deployment({
            is_current: true,
            url: '',
            environment: { domains: [hostile] },
          })
        )
      ).toBeNull()
    })
  }

  test('a hostile environment domain falls through to the deployment URL', () => {
    // One bad stored domain must not suppress an otherwise valid link.
    expect(
      resolvePrimaryUrl(
        deployment({
          is_current: true,
          url: 'https://good.example.com',
          environment: { domains: ['javascript:alert(1)'] },
        })
      )
    ).toBe('https://good.example.com')
  })

  test('a bare host:port keeps its port', () => {
    // Regression: a scheme regex without the `//` reads `app.example.com:` as
    // the scheme and drops the value entirely.
    expect(
      resolvePrimaryUrl(
        deployment({
          is_current: true,
          environment: { domains: ['app.example.com:8080'] },
        })
      )
    ).toBe('https://app.example.com:8080')
  })

  test('http scheme is preserved, not upgraded', () => {
    // Local / self-hosted installs are frequently HTTP-only; rewriting to
    // https would produce a dead link.
    expect(
      resolvePrimaryUrl(
        deployment({
          is_current: true,
          environment: { domains: ['http://app.127-0-0-1.sslip.io'] },
        })
      )
    ).toBe('http://app.127-0-0-1.sslip.io')
  })
})

describe('resolveStableUrl', () => {
  test('uses the environment domain even when the build is not current', () => {
    // `get_last_deployment` orders by created_at with no status filter, so the
    // newest deployment is not necessarily the current one: while a deploy runs,
    // or after one fails, `is_current` is false. The project header must still
    // link to the live site, not to that build's ephemeral, never-routed host.
    expect(
      resolveStableUrl(
        deployment({
          is_current: false,
          status: 'failed',
          url: 'http://observability-starter-7.127-0-0-1.sslip.io',
          environment: {
            domains: [
              'http://observability-starter-production.127-0-0-1.sslip.io',
            ],
          },
        })
      )
    ).toBe('http://observability-starter-production.127-0-0-1.sslip.io')
  })

  test('never falls back to the ephemeral deployment host', () => {
    expect(
      resolveStableUrl(
        deployment({
          is_current: false,
          url: 'http://observability-starter-7.127-0-0-1.sslip.io',
          environment: { domains: [] },
        })
      )
    ).toBeNull()
  })

  test('rejects a hostile environment domain rather than linking it', () => {
    expect(
      resolveStableUrl(
        deployment({
          is_current: true,
          environment: { domains: ['javascript:alert(1)'] },
        })
      )
    ).toBeNull()
  })
})

describe('resolveStableLink', () => {
  test('follows the primary address the backend names', () => {
    expect(
      resolveStableLink(
        deployment({
          environment: {
            domains: [
              'https://shop.example.com',
              'http://app-production.127-0-0-1.sslip.io',
            ],
            primary_url: 'https://shop.example.com',
          },
        })
      )
    ).toEqual({ url: 'https://shop.example.com', unavailableReason: null })
  })

  test('has no link and says why when nobody can reach the environment', () => {
    expect(
      resolveStableLink(
        deployment({
          environment: {
            domains: ['http://app-production.localho.st'],
            no_address_reason:
              'app-production.localho.st only resolves on this machine',
          },
        })
      )
    ).toEqual({
      url: null,
      unavailableReason:
        'app-production.localho.st only resolves on this machine',
    })
  })

  test('without an answer from the backend, domains[0] stays the link', () => {
    expect(
      resolveStableLink(
        deployment({
          environment: { domains: ['http://app.127-0-0-1.sslip.io'] },
        })
      )
    ).toEqual({
      url: 'http://app.127-0-0-1.sslip.io',
      unavailableReason: null,
    })
  })
})

describe('displayUrl', () => {
  test('drops the scheme and trailing slash', () => {
    expect(displayUrl('https://trawl-9222--app-production.example.com/')).toBe(
      'trawl-9222--app-production.example.com'
    )
  })

  test('keeps a non-default port, which the host needs to be reachable', () => {
    expect(displayUrl('http://app-production.localho.st:8110')).toBe(
      'app-production.localho.st:8110'
    )
  })

  test('leaves a bare hostname untouched', () => {
    expect(displayUrl('app.example.com')).toBe('app.example.com')
  })
})

describe('an address that opens only on the server', () => {
  const at = (environment: Partial<DeploymentResponse['environment']>) =>
    deployment({ is_current: true, environment })

  test('is told apart by what the server checked, and by its name before that', () => {
    const local = { primary_url: 'http://app.localho.st:8080' }
    expect(opensOnServerOnly(at(local), false)).toBe(true)
    expect(opensOnServerOnly(at(local), true)).toBe(false)
    expect(
      opensOnServerOnly(
        at({
          primary_url: 'http://app.example.internal',
          primary_extent: 'this_computer',
        }),
        false
      )
    ).toBe(true)
    expect(
      opensOnServerOnly(
        at({
          primary_url: 'http://app.example.internal',
          primary_extent: 'network',
        }),
        false
      )
    ).toBe(false)
  })

  test('is not offered as the link from another computer', () => {
    const local = at({
      primary_url: 'http://app.localho.st:8080',
      primary_extent: 'this_computer',
    })
    local.url = 'http://app-1.localho.st:8080'
    expect(resolvePrimaryUrl(local, false)).toBeNull()
    expect(resolvePrimaryUrl(local, true)).toBe('http://app.localho.st:8080')
    // One for the network still is, whatever the build's own host.
    const lan = at({
      primary_url: 'http://app.example.internal',
      primary_extent: 'network',
    })
    lan.url = 'http://app-1.localho.st:8080'
    expect(resolvePrimaryUrl(lan, false)).toBe('http://app.example.internal')
  })
})

describe('buildUrlEntries', () => {
  // A custom domain whose DNS points at the server's own loopback: only the
  // backend knows, the name says nothing.
  const onServerOnly = deployment({
    is_current: true,
    environment: {
      primary_url: 'http://shop.example.com:8080',
      primary_extent: 'this_computer',
      domains: ['http://shop.example.com:8080', 'https://app.example.com'],
      service_urls: [
        { service: 'web', port: 80, url: 'http://shop.example.com:8080' },
        { service: 'api', port: 81, url: 'https://api.example.com' },
      ],
    } as never,
  })
  const urls = (onServer: boolean) =>
    buildUrlEntries(onServerOnly, null, onServer).map((entry) => entry.url)

  test('leaves out an address that opens on the server only', () => {
    expect(urls(false)).toEqual([
      'https://app.example.com',
      'https://api.example.com',
    ])
  })

  test('lists it for someone at the server', () => {
    expect(urls(true)).toEqual([
      'http://shop.example.com:8080',
      'https://app.example.com',
      'https://api.example.com',
    ])
  })
})
