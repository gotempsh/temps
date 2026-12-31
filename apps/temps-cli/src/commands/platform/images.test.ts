// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { ReleaseImage, ReleaseImageUse } from '../../api/types.gen.js'
import { imageSections, plainReferences } from './images.js'

function image(name: string, used_as: ReleaseImageUse): ReleaseImage {
  const digest = `sha256:${'a'.repeat(64)}`
  return { reference: `${name}@${digest}`, digest, used_as, purpose: `runs ${name}` }
}

describe('imageSections', () => {
  test('groups by use in a fixed order and drops empty groups', () => {
    const sections = imageSections([
      image('sandbox:1', 'sandbox'),
      image('copy:1', 'helper'),
      image('db:1', 'service'),
      image('db:2', 'service'),
    ])
    expect(sections.map((section) => [section.title, section.images.length])).toEqual([
      ['Managed services', 2],
      ['Helpers', 1],
      ['Sandboxes', 1],
    ])
  })
})

describe('plainReferences', () => {
  test('is one reference per line and nothing else', () => {
    const output = plainReferences([image('db:1', 'service'), image('copy:1', 'helper')])
    expect(output.split('\n')).toEqual([
      `db:1@sha256:${'a'.repeat(64)}`,
      `copy:1@sha256:${'a'.repeat(64)}`,
    ])
  })
})
