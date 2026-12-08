// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, renderHook } from '@testing-library/react'
import { installBrowserWindow } from '../../../../../src/test/dom'
import { usePendingEditSlot } from './use-debounced-commit'

installBrowserWindow()
afterEach(cleanup)

test('an editor leaving after another took the slot does not clear the newer one', () => {
  const { result } = renderHook(() => usePendingEditSlot())
  const flushed: string[] = []
  const add = { flush: () => flushed.push('add'), cancel: () => {} }
  const chip = { flush: () => flushed.push('chip'), cancel: () => {} }
  result.current.claim(add)
  result.current.claim(chip)
  result.current.release(add)
  result.current.flush()
  expect(flushed).toEqual(['chip'])
  result.current.release(chip)
  result.current.flush()
  expect(flushed).toEqual(['chip'])
})

test('the slot reports whether its bar is still mounted', () => {
  const view = renderHook(() => usePendingEditSlot())
  const slot = view.result.current
  expect(slot.barMounted()).toBe(true)
  view.unmount()
  expect(slot.barMounted()).toBe(false)
})
