// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { ReleaseImage, ReleaseImageUse } from '@/api/client/types.gen'
import { releaseImageSections, splitReference } from './release-images'

const DIGEST = `sha256:${'a'.repeat(64)}`

function image(name: string, used_as: ReleaseImageUse): ReleaseImage {
  return {
    reference: `${name}@${DIGEST}`,
    digest: DIGEST,
    used_as,
    purpose: `runs ${name}`,
  }
}

test('images are grouped by use in a fixed order, without empty groups', () => {
  const sections = releaseImageSections([
    image('sandbox:1', 'sandbox'),
    image('db:1', 'service'),
    image('db:2', 'service'),
  ])
  expect(sections.map((s) => [s.title, s.images.length])).toEqual([
    ['Managed services', 2],
    ['Sandboxes', 1],
  ])
})

test('a reference is split at its digest, with or without a tag', () => {
  expect(splitReference(`ghcr.io/example/db:18@${DIGEST}`)).toEqual({
    name: 'ghcr.io/example/db:18',
    digest: DIGEST,
  })
  expect(splitReference(`ghcr.io/example/db@${DIGEST}`).name).toBe(
    'ghcr.io/example/db'
  )
})
