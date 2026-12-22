// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { DeployedImage } from './DeployedImage'

installBrowserWindow()
afterEach(cleanup)

const DIGEST = `sha256:${'a'.repeat(64)}`
const IMAGE = `registry.example.com/team/app@${DIGEST}`

test('a tag is shown with the digest it named when it was deployed', () => {
  const view = render(
    <DeployedImage
      deployment={{
        resolved_image: IMAGE,
        image_digest: DIGEST,
        metadata: { externalImageRef: 'registry.example.com/team/app:main' },
      }}
    />
  )
  expect(view.getByText('registry.example.com/team/app:main')).toBeTruthy()
  expect(view.getByText(DIGEST)).toBeTruthy()
})

test('an image deployed by digest is shown once', () => {
  const view = render(
    <DeployedImage
      deployment={{
        resolved_image: IMAGE,
        image_digest: DIGEST,
        metadata: { externalImageRef: IMAGE },
      }}
    />
  )
  expect(view.getAllByText(IMAGE)).toHaveLength(1)
  expect(view.queryByText(DIGEST)).toBeNull()
})

test('nothing is claimed about an image with no recorded digest', () => {
  const view = render(
    <DeployedImage
      deployment={{
        resolved_image: null,
        image_digest: null,
        metadata: { externalImageRef: 'app:1' },
      }}
    />
  )
  expect(view.container.innerHTML).toBe('')
})
