// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { CLOUD_AI_METADATA_KEYS } from './cloud-ai-metadata'
import {
  cloudRequestPathAllowed,
  nextCloudAllowlist,
  withCloudRequestPath,
} from './cloud-request-path'

describe('Cloud request path consent', () => {
  test('adds and removes exactly the two request path keys', () => {
    const added = withCloudRequestPath(['service.version'], true)
    expect(added).toEqual(['service.version', 'url.path', 'http.target'])
    expect(cloudRequestPathAllowed(added)).toBe(true)
    expect(withCloudRequestPath(added, false)).toEqual(['service.version'])
    expect(cloudRequestPathAllowed(['url.path'])).toBe(false)
  })

  test('applies both changes to the latest allowlist, keeping other keys', () => {
    expect(
      nextCloudAllowlist(['service.version'], {
        aiMetadata: null,
        requestPath: null,
      })
    ).toBeNull()
    const both = nextCloudAllowlist(['service.version'], {
      aiMetadata: true,
      requestPath: true,
    })
    expect(both).toContain('service.version')
    expect(both).toContain('url.path')
    expect(both).toContain('http.target')
    for (const key of CLOUD_AI_METADATA_KEYS) expect(both).toContain(key)
    expect(
      nextCloudAllowlist(both ?? [], { aiMetadata: null, requestPath: false })
    ).toEqual(['service.version', ...CLOUD_AI_METADATA_KEYS])
  })
})
