// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { rowStateLabel, rowStateTone, type TreeState } from '@/lib/entity-tree'
import { installBrowserWindow } from '@/test/dom'
import { RowState } from './RowState'

installBrowserWindow()
afterEach(cleanup)

function dot(state: TreeState) {
  const { container } = render(<RowState state={state} />)
  const element = container.querySelector<HTMLElement>('[data-tone]')
  if (!element) throw new Error('no dot rendered')
  return element
}

test('each tone is a dot in its colour, with its word kept for hover and screen readers', () => {
  const cases: [TreeState['tone'], string, string][] = [
    ['ok', 'Up', 'bg-emerald-500'],
    ['warn', 'Degraded', 'bg-amber-500'],
    ['bad', 'Down', 'bg-red-500'],
    ['idle', 'Not deployed', 'border'],
  ]
  for (const [tone, label, colour] of cases) {
    const element = dot({ tone, label })
    expect(element.dataset.tone).toBe(tone)
    expect(element.className).toContain(colour)
    expect(element.title).toBe(label)
    expect(element.textContent).toBe(label)
    expect(element.querySelector('.sr-only')?.textContent).toBe(label)
    cleanup()
  }
})

test('trouble is no longer written out beside the name', () => {
  const element = dot({ tone: 'warn', label: 'Degraded' })
  // The only text is the screen-reader copy inside the dot.
  expect(element.firstElementChild?.className).toBe('sr-only')
})

test('a service visitors cannot reach takes the worse of its two states', () => {
  const upNotReachable: TreeState = {
    tone: 'ok',
    label: 'Up',
    reach: { tone: 'bad', label: 'not reachable' },
  }
  expect(rowStateTone(upNotReachable)).toBe('bad')
  expect(rowStateLabel(upNotReachable)).toBe('Up · not reachable')
  expect(
    rowStateTone({
      tone: 'bad',
      label: 'Down',
      reach: { tone: 'warn', label: 'partly reachable' },
    })
  ).toBe('bad')
  const element = dot(upNotReachable)
  expect(element.title).toBe('Up · not reachable')
  expect(element.className).toContain('bg-red-500')
})

test('a row that is not about health keeps its words', () => {
  const { container } = render(
    <RowState
      state={{ tone: 'idle', label: 'This computer only', said: true }}
    />
  )
  expect(container.querySelector('[data-tone]')).toBeNull()
  expect(container.textContent).toBe('This computer only')
})

test('no state renders nothing', () => {
  const { container } = render(<RowState state={undefined} />)
  expect(container.innerHTML).toBe('')
})
