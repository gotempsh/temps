// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, renderHook } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { useRefusedRead } from './useRefusedRead'

installBrowserWindow()
afterEach(cleanup)

const FORBIDDEN = { title: 'Forbidden', status: 403 }
const OUTAGE = new TypeError('Failed to fetch')

test('a refusal lasts through an outage, until a read works', () => {
  const hook = renderHook(useRefusedRead, {
    initialProps: { error: null as unknown, dataUpdatedAt: 10 },
  })
  const after = (error: unknown, dataUpdatedAt: number) => {
    hook.rerender({ error, dataUpdatedAt })
    return hook.result.current
  }
  expect(hook.result.current).toBe(false)
  expect(after(OUTAGE, 10)).toBe(false)
  expect(after(FORBIDDEN, 10)).toBe(true)
  expect(after(OUTAGE, 10)).toBe(true)
  expect(after(null, 20)).toBe(false)
  expect(after(OUTAGE, 20)).toBe(false)
})
