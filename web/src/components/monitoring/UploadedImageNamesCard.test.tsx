// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { away, done, showWithImageNames } from '@/test/uploaded-image-names'
import { UploadedImageNamesCard } from './UploadedImageNamesCard'

installBrowserWindow()
afterEach(cleanup)

test('the server page lists every server with names or a failed look', () => {
  const view = showWithImageNames(<UploadedImageNamesCard />, [
    done,
    away,
    {
      ...done,
      node_id: 4,
      node_name: 'worker-4',
      removed_count: 0,
      removed: [],
      kept_count: 0,
      kept: [],
    },
  ])
  const control = view.getByRole('region', { name: 'Control plane' })
  expect(control.textContent).toContain('web:1 sha256:aa')
  expect(control.textContent).toContain('1 name more in the server log.')
  expect(control.textContent).toContain(
    'tool:1: the container helper was created from it'
  )
  expect(view.getByRole('region', { name: 'worker-3' }).textContent).toContain(
    'Not finished, tried again later: the server is offline'
  )
  expect(view.queryByRole('region', { name: 'worker-4' })).toBeNull()
})

test('the server page says nothing when there is nothing to tell', () => {
  const view = showWithImageNames(<UploadedImageNamesCard />, [])
  expect(view.container.textContent).toBe('')
  cleanup()
  expect(
    showWithImageNames(<UploadedImageNamesCard />, [done], 'user').container
      .textContent
  ).toBe('')
})
