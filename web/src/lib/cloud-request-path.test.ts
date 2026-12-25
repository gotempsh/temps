// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { CLOUD_AI_METADATA_KEYS } from './cloud-ai-metadata'
import {
  cloudRequestPathState,
  nextCloudAllowlist,
  requestPathChange,
  withCloudRequestPath,
} from './cloud-request-path'

describe('Cloud request path consent', () => {
  test('adds and removes exactly the two request path keys', () => {
    const added = withCloudRequestPath(['service.version'], true)
    expect(added).toEqual(['service.version', 'url.path', 'http.target'])
    expect(cloudRequestPathState(added)).toBe(true)
    expect(withCloudRequestPath(added, false)).toEqual(['service.version'])
    expect(cloudRequestPathState(['service.version'])).toBe(false)
  })

  test('one allowed key is partial consent, and clearing it is a change', () => {
    expect(cloudRequestPathState(['http.target'])).toBe('indeterminate')
    expect(withCloudRequestPath(['a', 'http.target'], false)).toEqual(['a'])
    expect(requestPathChange(false, 'indeterminate')).toBe(false)
    expect(requestPathChange(true, 'indeterminate')).toBe(true)
    expect(requestPathChange('indeterminate', 'indeterminate')).toBeNull()
    expect(requestPathChange(true, true)).toBeNull()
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
