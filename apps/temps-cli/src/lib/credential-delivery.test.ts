// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { describeDeliveryMode, parseDeliveryMode } from './credential-delivery.js'

describe('credential delivery flags', () => {
  test('--mode takes the API values, case-insensitively', () => {
    expect(parseDeliveryMode(undefined)).toBeUndefined()
    expect(parseDeliveryMode('File')).toBe('file')
    expect(parseDeliveryMode(' env ')).toBe('env')
    expect(() => parseDeliveryMode('wrapper')).toThrow(/Expected one of: env, file/)
  })

  test('each mode says where a credential ends up', () => {
    expect(describeDeliveryMode('file', '/run/secrets')).toContain('files under /run/secrets')
    expect(describeDeliveryMode('file', '/run/secrets')).toContain('NAME_FILE')
    expect(describeDeliveryMode('env', '/run/secrets')).toContain('container environment')
  })
})
