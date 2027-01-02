// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  logPaneEmptyMessage,
  mergedStreamStatus,
  streamLabel,
} from './log-stream-status'

test('merged streams report connecting, then connected once any is open', () => {
  expect(mergedStreamStatus(['connecting', 'connecting'])).toBe('connecting')
  expect(mergedStreamStatus(['connected', 'connecting'])).toBe('connected')
})

test('a stream that is down does not hide the lines of the one still open', () => {
  expect(mergedStreamStatus(['connected', 'error'])).toBe('connected')
  expect(mergedStreamStatus(['reconnecting', 'connected'])).toBe('connected')
})

test('the merged status is final only once every stream has stopped trying', () => {
  expect(mergedStreamStatus(['error', 'reconnecting'])).toBe('reconnecting')
  expect(mergedStreamStatus(['error', 'error'])).toBe('error')
  expect(mergedStreamStatus(['complete', 'connecting'])).toBe('connecting')
  expect(mergedStreamStatus(['complete', 'complete'])).toBe('complete')
  // An end does not excuse the stream that could not connect.
  expect(mergedStreamStatus(['complete', 'error'])).toBe('error')
})

test('the status line says Live only while the stream is open', () => {
  expect(streamLabel('connected', false)).toBe('Live')
  for (const status of [
    'connecting',
    'reconnecting',
    'complete',
    'error',
  ] as const) {
    expect(streamLabel(status, false)).not.toContain('Live')
  }
  expect(streamLabel('connecting', true)).toBe('Not streaming')
})

test('an empty pane says why, unless a connection alert already does', () => {
  const live = {
    mode: 'live',
    status: 'connected',
    totalLines: 0,
    noContainers: false,
    allContainers: false,
  } as const
  expect(logPaneEmptyMessage(live)).toContain('this container')
  expect(logPaneEmptyMessage({ ...live, allContainers: true })).toContain(
    'these containers'
  )
  for (const status of [
    'connecting',
    'reconnecting',
    'error',
    'complete',
  ] as const) {
    expect(logPaneEmptyMessage({ ...live, status })).toBeNull()
  }
  expect(logPaneEmptyMessage({ ...live, totalLines: 4 })).toBe(
    'No lines match the selected levels.'
  )
  expect(logPaneEmptyMessage({ ...live, mode: 'pause' })).toContain('Paused')
  expect(logPaneEmptyMessage({ ...live, mode: 'interval' })).toContain('window')
  expect(
    logPaneEmptyMessage({ ...live, status: 'connecting', noContainers: true })
  ).toBe('No containers are running in this environment.')
})
