// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { act, renderHook } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { useZoomSelection } from './useZoomSelection'

installBrowserWindow()

const dragged = {
  from: new Date('2026-11-09T10:00:00Z'),
  to: new Date('2026-11-09T12:00:00Z'),
}

test('a dragged window waits on the range it was dragged on', () => {
  const { result } = renderHook(() => useZoomSelection('24hours||'))
  act(() => result.current[1](dragged))
  expect(result.current[0]).toEqual(dragged)
  act(() => result.current[1](null))
  expect(result.current[0]).toBeNull()
})

test('a range change drops the dragged window, and going back does not revive it', () => {
  const { result, rerender } = renderHook(({ key }) => useZoomSelection(key), {
    initialProps: { key: '24hours||' },
  })
  act(() => result.current[1](dragged))
  rerender({ key: '7days||' })
  expect(result.current[0]).toBeNull()
  // Selecting on the new range is its own.
  act(() => result.current[1](dragged))
  expect(result.current[0]).toEqual(dragged)
  rerender({ key: '24hours||' })
  expect(result.current[0]).toBeNull()
})

test('Back to the old range does not bring its dragged window back', () => {
  const { result, rerender } = renderHook(({ key }) => useZoomSelection(key), {
    initialProps: { key: '24hours||' },
  })
  act(() => result.current[1](dragged))
  rerender({ key: '7days||' })
  rerender({ key: '24hours||' })
  expect(result.current[0]).toBeNull()
})
