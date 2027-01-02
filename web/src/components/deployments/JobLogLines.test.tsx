// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { act, cleanup, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import {
  installFakeLogPaneLayout,
  LOG_LINE_HEIGHT,
} from '@/test/fake-log-pane-layout'
import { JobLogLines } from './JobLogLines'
import type { JobLogEntry } from './job-log-state'

installBrowserWindow()
installFakeLogPaneLayout()

const LINE = LOG_LINE_HEIGHT

afterEach(() => {
  cleanup()
  document.getSelection()?.removeAllRanges()
})

const ESC = String.fromCharCode(27)
const entry = (line: number, message = `step ${line}`): JobLogEntry => ({
  level: 'info',
  message,
  timestamp: '2026-01-01T00:00:00.000Z',
  line,
})
const lines = (from: number, to: number) =>
  Array.from({ length: to - from + 1 }, (_, index) => entry(from + index))

function show(logs: JobLogEntry[]) {
  const view = render(<JobLogLines logs={logs} empty="nothing here" />)
  const pane = view.container.querySelector<HTMLElement>('.h-96')
  if (!pane) throw new Error('no log pane')
  const drawn = () =>
    [...pane.querySelectorAll<HTMLElement>('[data-row-key]')].map((row) =>
      Number(row.dataset.rowKey)
    )
  return {
    ...view,
    pane,
    drawn,
    row: (line: number) => pane.querySelector(`[data-row-key="${line}"]`),
    scrollTo: (top: number) =>
      act(() => {
        pane.scrollTop = top
        pane.dispatchEvent(new Event('scroll'))
      }),
    update: (next: JobLogEntry[]) =>
      act(async () => {
        view.rerender(<JobLogLines logs={next} empty="nothing here" />)
        await new Promise((resolve) => setTimeout(resolve, 20))
      }),
  }
}

/** Let scroll events and the updates they cause happen. */
const settle = () =>
  act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 20))
  })

test('a 10,000-line log draws only the lines around the newest one', async () => {
  const view = show(lines(1, 10_000))
  await settle()
  expect(view.drawn().length).toBeLessThan(100)
  expect(view.drawn()).toContain(10_000)
  expect(view.drawn()).not.toContain(1)

  view.scrollTo(0)
  expect(view.drawn()).toContain(1)
  expect(view.drawn()).not.toContain(10_000)
  expect(view.drawn().length).toBeLessThan(100)
})

test('a short log is drawn whole, and no lines show the placeholder', () => {
  const short = show(lines(1, 200))
  expect(short.drawn()).toHaveLength(200)
  cleanup()
  const none = show([])
  expect(none.drawn()).toEqual([])
  expect(none.pane.textContent).toBe('nothing here')
})

test('messages keep their line breaks and colours, and are escaped', () => {
  const view = show([entry(1, `${ESC}[32mok${ESC}[0m <b>\nat frame`)])
  const message = view.row(1)?.querySelector('.whitespace-pre')
  expect(message?.textContent).toBe('ok <b>\nat frame')
  expect(message?.querySelector('b')).toBeNull()
  expect(message?.querySelector('span')?.textContent).toBe('ok')
})

test('new lines are followed at the end, and not by a reader who scrolled up', async () => {
  const view = show(lines(1, 1000))
  await view.update(lines(1, 1050))
  expect(view.drawn()).toContain(1050)

  view.scrollTo(5000)
  await view.update(lines(1, 1100))
  expect(view.pane.scrollTop).toBe(5000)

  view.scrollTo(view.pane.scrollHeight)
  await view.update(lines(1, 1150))
  expect(view.drawn()).toContain(1150)
})

// Two writers to one log can give two lines the same number.
test('lines that share a number are all drawn, and leave when they scroll away', async () => {
  const logs = lines(1, 1000).flatMap((log) =>
    log.line % 10 === 0 ? [log, { ...log, message: 'its twin' }] : [log]
  )
  const view = show(logs)
  await settle()
  for (const line of [700, 500, 200, 100, 400, 0]) view.scrollTo(line * LINE)
  const messages = [...view.pane.querySelectorAll('.whitespace-pre')].map(
    (message) => message.textContent
  )
  expect(messages).toEqual(
    logs.slice(0, messages.length).map((log) => log.message)
  )
  expect(messages.length).toBeLessThan(100)
})

test('a reader stays on their line when old lines fall off the top', async () => {
  const view = show(lines(1, 10_000))
  view.scrollTo(100 * LINE)
  await view.update(lines(41, 10_040))
  expect(view.pane.scrollTop).toBe(60 * LINE)
})

test('the ends of a selection stay drawn when they scroll away', () => {
  const view = show(lines(1, 1500))
  view.scrollTo(0)
  const start = view.row(3)?.querySelector('.whitespace-pre')?.firstChild
  if (!start) throw new Error('line 3 is not drawn')
  document.getSelection()?.setBaseAndExtent(start, 0, start, 4)
  view.scrollTo(900 * LINE)
  expect(view.drawn()[0]).toBe(3)
  expect(view.drawn()).not.toContain(4)
  expect(view.drawn().length).toBeLessThan(100)
})

test('copying a selection draws every line in it first, then lets them go', async () => {
  const view = show(lines(1, 1500))
  view.scrollTo(0)
  const text = (line: number) => {
    const node = view.row(line)?.querySelector('.whitespace-pre')?.firstChild
    if (!node) throw new Error(`line ${line} is not drawn`)
    return node
  }
  const start = text(3)
  document.getSelection()?.setBaseAndExtent(start, 0, start, 4)
  view.scrollTo(900 * LINE)
  document.getSelection()?.setBaseAndExtent(start, 0, text(901), 8)

  await act(async () => {
    document.dispatchEvent(new Event('copy'))
    expect(view.drawn()).toEqual(lines(1, 1500).map((log) => log.line))
    expect(start.isConnected).toBe(true)
    await new Promise((resolve) => setTimeout(resolve, 20))
  })
  expect(view.drawn().length).toBeLessThan(100)
})

test('copying something else leaves the log as it is', () => {
  const view = show(lines(1, 1500))
  const before = view.drawn()
  const outside = document.createElement('p')
  outside.textContent = 'elsewhere'
  document.body.append(outside)
  document.getSelection()?.selectAllChildren(outside)
  act(() => void document.dispatchEvent(new Event('copy')))
  expect(view.drawn()).toEqual(before)
  outside.remove()
})

test("the browser's find sees every line", () => {
  const view = show(lines(1, 1000))
  act(
    () =>
      void window.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'f', ctrlKey: true })
      )
  )
  expect(view.drawn()).toHaveLength(1000)
})
