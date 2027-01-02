// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { createLiveLineBatch } from './live-line-batch'

const realRequest = globalThis.requestAnimationFrame
const realCancel = globalThis.cancelAnimationFrame
let frames: Map<number, () => void>

beforeEach(() => {
  frames = new Map()
  let next = 1
  globalThis.requestAnimationFrame = ((callback: () => void) => {
    frames.set(next, callback)
    return next++
  }) as typeof requestAnimationFrame
  globalThis.cancelAnimationFrame = (id) => void frames.delete(id)
})
afterEach(() => {
  globalThis.requestAnimationFrame = realRequest
  globalThis.cancelAnimationFrame = realCancel
})

const nextFrame = () => {
  const due = [...frames.values()]
  frames.clear()
  for (const callback of due) callback()
}

test('lines that arrive within one frame are delivered together, in order', () => {
  const delivered: number[][] = []
  const batch = createLiveLineBatch<number>(
    (lines) => delivered.push(lines),
    10
  )
  batch.push(1)
  batch.push(2)
  batch.push(3)
  expect(delivered).toEqual([])
  expect(frames.size).toBe(1)
  nextFrame()
  expect(delivered).toEqual([[1, 2, 3]])

  batch.push(4)
  nextFrame()
  expect(delivered).toEqual([[1, 2, 3], [4]])
})

test('a tab without animation frames still gets its lines', async () => {
  const delivered: number[][] = []
  const batch = createLiveLineBatch<number>(
    (lines) => delivered.push(lines),
    10
  )
  batch.push(1)
  await new Promise((resolve) => setTimeout(resolve, 320))
  expect(delivered).toEqual([[1]])
  expect(frames.size).toBe(0)
})

test('flush delivers what is waiting once, and nothing when nothing is', () => {
  const delivered: number[][] = []
  const batch = createLiveLineBatch<number>(
    (lines) => delivered.push(lines),
    10
  )
  batch.flush()
  batch.push(1)
  batch.flush()
  nextFrame()
  batch.flush()
  expect(delivered).toEqual([[1]])
})

test('only the newest lines wait, however many arrive', () => {
  const delivered: number[][] = []
  const batch = createLiveLineBatch<number>(
    (lines) => delivered.push(lines),
    10
  )
  for (let line = 1; line <= 1005; line += 1) batch.push(line)
  batch.flush()
  expect(delivered).toEqual([
    [996, 997, 998, 999, 1000, 1001, 1002, 1003, 1004, 1005],
  ])
})
