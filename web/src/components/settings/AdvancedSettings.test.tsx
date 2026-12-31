// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { AdvancedSettings } from './AdvancedSettings'

installBrowserWindow()
afterEach(cleanup)

const fold = (container: HTMLElement) =>
  container.querySelector(
    'details[data-advanced-settings]'
  ) as HTMLDetailsElement

function Subject({ set, open }: { set?: number; open?: boolean }) {
  return (
    <form>
      <AdvancedSettings
        summary="Request timeouts, stop timeout"
        set={set}
        open={open}
      >
        <input aria-label="Seconds" type="number" max={10} />
      </AdvancedSettings>
    </form>
  )
}

test('folded while nothing inside is set, naming what is inside', () => {
  const view = render(<Subject />)
  expect(fold(view.container).open).toBe(false)
  const summary = view.container.querySelector('summary')
  expect(summary?.textContent).toBe('AdvancedRequest timeouts, stop timeout')
  expect(view.container.querySelector('[data-advanced-set]')).toBeNull()
})

test('open when a setting inside differs from its default, and it says how many', () => {
  const view = render(<Subject set={2} />)
  expect(fold(view.container).open).toBe(true)
  expect(view.container.querySelector('[data-advanced-set]')?.textContent).toBe(
    '2 set'
  )
})

test('opens when settings arrive set after the first render', () => {
  const view = render(<Subject set={0} />)
  expect(fold(view.container).open).toBe(false)
  view.rerender(<Subject set={1} />)
  expect(fold(view.container).open).toBe(true)
})

test('opens for a setting that needs the reader, such as one with an error', () => {
  const view = render(<Subject />)
  view.rerender(<Subject open />)
  expect(fold(view.container).open).toBe(true)
})

test('closing it is the reader’s: it stays closed, and still says what is set', () => {
  const view = render(<Subject set={1} />)
  fold(view.container).open = false
  view.rerender(<Subject set={1} />)
  expect(fold(view.container).open).toBe(false)
  expect(view.container.querySelector('[data-advanced-set]')?.textContent).toBe(
    '1 set'
  )
})

test('a field the browser refuses on submit opens the fold it is in', () => {
  const view = render(<Subject />)
  expect(fold(view.container).open).toBe(false)
  fireEvent.invalid(view.getByLabelText('Seconds', { selector: 'input' }))
  expect(fold(view.container).open).toBe(true)
})

test('an error opens a fold the reader closed over a setting they set', () => {
  const view = render(<Subject set={1} />)
  fold(view.container).open = false
  view.rerender(<Subject set={1} open />)
  expect(fold(view.container).open).toBe(true)
})
