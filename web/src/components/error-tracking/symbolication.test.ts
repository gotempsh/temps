// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  setupHref,
  symbolicationProblems,
  symbolicationTitle,
} from './symbolication'

describe('symbolicationProblems', () => {
  test('one entry per reason, most frames first', () => {
    const missing = {
      reason: 'missing_proguard_mapping',
      source_map: 'proguard 1f2e…',
      detail: 'Upload the mapping for this build.',
      setup_path: 'errors/setup',
    }
    const problems = symbolicationProblems([
      { symbolication_error: { reason: 'malformed_source_map' } },
      { symbolication_error: missing },
      {},
      { symbolication_error: missing },
    ])
    expect(problems).toEqual([
      {
        reason: 'missing_proguard_mapping',
        title: 'No ProGuard/R8 mapping for this build',
        detail: 'Upload the mapping for this build.',
        setupPath: 'errors/setup',
        frames: 2,
      },
      {
        reason: 'malformed_source_map',
        title: 'The source map could not be read',
        detail: null,
        setupPath: null,
        frames: 1,
      },
    ])
  })

  test('frames without an error give no notice', () => {
    expect(symbolicationProblems([{}, {}])).toEqual([])
  })

  test('an unknown reason still says what the server sent', () => {
    expect(symbolicationTitle('new_reason')).toBe(
      'Not symbolicated (new_reason)'
    )
  })
})

describe('setupHref', () => {
  test('a project-relative path links under the project', () => {
    expect(setupHref('shop', 'errors/setup')).toBe(
      '/projects/shop/errors/setup'
    )
  })

  test('anything else is not linked', () => {
    expect(setupHref('shop', 'https://example.test/x')).toBeNull()
    expect(setupHref('shop', '//example.test')).toBeNull()
    expect(setupHref('shop', 'errors/../../admin')).toBeNull()
  })
})
