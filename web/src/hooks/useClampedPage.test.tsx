// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, renderHook } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { useClampedPage } from './useClampedPage'

installBrowserWindow()
afterEach(cleanup)

function track(page: number, total: number | undefined, pageSize = 20) {
  const pages: number[] = []
  renderHook(() =>
    useClampedPage(page, (next) => pages.push(next), total, pageSize)
  )
  return pages
}

test('removing the only item on the last page goes back a page', () => {
  // 21 items had two pages; after removing one, page 2 no longer exists.
  expect(track(2, 20)).toEqual([1])
})

test('a page that still exists is left alone', () => {
  expect(track(2, 21)).toEqual([])
  expect(track(1, 0)).toEqual([])
})

test('an unknown total leaves the page alone', () => {
  expect(track(3, undefined)).toEqual([])
})

test('emptying the list goes back to the first page', () => {
  expect(track(4, 0)).toEqual([1])
})
