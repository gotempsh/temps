// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  missingMappingUuids,
  problemHref,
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
        missingMappings: [],
        partial: false,
      },
      {
        reason: 'malformed_source_map',
        title: 'The source map could not be read',
        detail: null,
        setupPath: null,
        frames: 1,
        missingMappings: [],
        partial: false,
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

const A = '3f1c2e4d-0a1b-4c2d-8e3f-112233445566'
const B = '9a8b7c6d-5e4f-4a3b-9c2d-665544332211'

describe('missingMappingUuids', () => {
  test('reads every proguard:<uuid> the note names, once each', () => {
    expect(
      missingMappingUuids({
        reason: 'missing_proguard_mapping',
        source_map: `proguard:${A}, proguard:${B.toUpperCase()}, proguard:${A}`,
      })
    ).toEqual([A, B])
  })

  test('ignores anything that is not a mapping UUID', () => {
    expect(
      missingMappingUuids({
        reason: 'missing_proguard_mapping',
        source_map: 'proguard 3f1c, proguard:not-a-uuid, bundle.js.map',
      })
    ).toEqual([])
    expect(
      missingMappingUuids({
        reason: 'malformed_source_map',
        source_map: `proguard:${A}`,
      })
    ).toEqual([])
  })
})

describe('a missing mapping', () => {
  const note = {
    reason: 'missing_proguard_mapping',
    source_map: `proguard:${A}`,
    setup_path: 'errors/setup',
  }

  test('lists its UUIDs and says when other app frames were mapped', () => {
    const [all] = symbolicationProblems([
      { symbolication_error: note, in_app: true },
      { in_app: false },
    ])
    expect(all.missingMappings).toEqual([A])
    expect(all.partial).toBe(false)
    expect(all.title).toBe('No ProGuard/R8 mapping for this build')

    const [some] = symbolicationProblems([
      { symbolication_error: note, in_app: true },
      { in_app: true },
    ])
    expect(some.partial).toBe(true)
    expect(some.title).toBe('Some frames still need a mapping')
  })

  test('links to the mappings section, not the stored errors/setup', () => {
    const [problem] = symbolicationProblems([{ symbolication_error: note }])
    expect(problemHref('shop', problem, 42)).toBe(
      `/projects/shop/errors/source-maps?mapping=${A}&from=42#proguard-mappings`
    )
    expect(problemHref('shop', problem)).toBe(
      `/projects/shop/errors/source-maps?mapping=${A}#proguard-mappings`
    )
  })

  test('other reasons keep their own path, and unsafe ones stay unlinked', () => {
    expect(
      problemHref('shop', {
        reason: 'malformed_source_map',
        setupPath: 'errors/source-maps',
        missingMappings: [],
      })
    ).toBe('/projects/shop/errors/source-maps')
    expect(
      problemHref('shop', {
        reason: 'malformed_source_map',
        setupPath: 'https://example.test/x',
        missingMappings: [],
      })
    ).toBeNull()
    expect(
      problemHref('shop', {
        reason: 'malformed_source_map',
        setupPath: null,
        missingMappings: [],
      })
    ).toBeNull()
  })
})
