// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { installBrowserWindow } from '../../../../../src/test/dom'
import { exampleFilters as schema } from '../test-schema'
import type { AnyFilterValue, FilterField, FilterOptionSource } from '../types'
import { FieldEditor } from './field-editor'

installBrowserWindow()
afterEach(cleanup)

function edit(
  id: string,
  {
    value,
    source,
    debounceMs = 20,
  }: {
    value?: AnyFilterValue
    source?: FilterOptionSource
    debounceMs?: number
  } = {}
) {
  const changes: (AnyFilterValue | undefined)[] = []
  let done = 0
  const field = schema.byId.get(id) as FilterField
  const view = render(
    <FieldEditor
      field={field}
      value={value}
      source={source}
      debounceMs={debounceMs}
      onChange={(next) => changes.push(next)}
      onDone={() => {
        done++
      }}
    />
  )
  return { ...view, changes, done: () => done }
}

describe('enum', () => {
  test('lists options with compact counts and applies one on click', () => {
    const view = edit('service', {
      source: {
        options: [
          { value: '12', label: 'web', count: 12300 },
          { value: '13', label: 'api', count: 412 },
        ],
      },
    })
    const web = view.getByRole('option', { name: /web/ })
    expect(web.textContent).toContain('12k')
    fireEvent.click(view.getByRole('option', { name: /api/ }))
    expect(view.changes).toEqual(['13'])
    expect(view.done()).toBe(1)
  })

  test('a selected value missing from the options is still listed', () => {
    const view = edit('service', {
      value: '99',
      source: { options: [{ value: '12', label: 'web' }] },
    })
    expect(view.getByRole('option', { name: /99/ }).textContent).toContain(
      'Selected'
    )
  })

  test('loading shows skeleton rows, not "no values"', () => {
    const view = edit('service', { source: { isLoading: true } })
    expect(view.getByText('Loading service options')).toBeDefined()
    expect(view.queryByText('No values in this range.')).toBeNull()
  })

  test('a failed lookup offers retry instead of claiming there are no values', () => {
    let retries = 0
    const view = edit('service', {
      source: { isError: true, onRetry: () => retries++ },
    })
    expect(view.getByText('Could not load service options.')).toBeDefined()
    expect(view.queryByText('No values in this range.')).toBeNull()
    fireEvent.click(view.getByRole('button', { name: 'Retry' }))
    expect(retries).toBe(1)
  })

  test('a failed refresh keeps the options it had usable', () => {
    let retries = 0
    const view = edit('service', {
      source: {
        options: [{ value: '12', label: 'web' }],
        isError: true,
        onRetry: () => retries++,
      },
    })
    expect(view.getByText('Could not refresh service options.')).toBeDefined()
    fireEvent.click(view.getByRole('button', { name: 'Retry' }))
    expect(retries).toBe(1)
    fireEvent.click(view.getByRole('option', { name: /web/ }))
    expect(view.changes).toEqual(['12'])
  })

  test('a page that searches on the server hears what was typed', () => {
    const searched: string[] = []
    const view = edit('service', {
      source: {
        options: [{ value: '12', label: 'web' }],
        onSearch: (query) => searched.push(query),
      },
    })
    fireEvent.change(view.getByPlaceholderText('Search service…'), {
      target: { value: ' billing ' },
    })
    expect(searched).toEqual(['billing'])
  })

  test('multiple toggles values and stays open', () => {
    const view = edit('country', {
      value: ['Spain'],
      source: { options: [{ value: 'Spain' }, { value: 'France' }] },
    })
    fireEvent.click(view.getByRole('option', { name: /France/ }))
    expect(view.changes).toEqual([['Spain', 'France']])
    expect(view.done()).toBe(0)
  })

  test('allowCustom offers the typed value', () => {
    const view = edit('country', { source: { options: [{ value: 'Spain' }] } })
    fireEvent.change(view.getByPlaceholderText('Search country…'), {
      target: { value: 'Atlantis' },
    })
    fireEvent.click(view.getByRole('option', { name: 'Use “Atlantis”' }))
    expect(view.changes).toEqual([['Atlantis']])
  })

  test('Remove filter clears the value', () => {
    const view = edit('method', { value: 'GET' })
    fireEvent.click(view.getByRole('button', { name: 'Remove filter' }))
    expect(view.changes).toEqual([undefined])
    expect(view.done()).toBe(1)
  })
})

describe('text', () => {
  test('typing applies after the pause; Enter applies and closes', async () => {
    const view = edit('path')
    const input = view.getByLabelText('Path')
    fireEvent.change(input, { target: { value: '/api' } })
    expect(view.changes).toEqual([])
    await waitFor(() =>
      expect(view.changes).toEqual([{ op: 'contains', value: '/api' }])
    )
    fireEvent.change(input, { target: { value: '/api/v2' } })
    fireEvent.keyDown(input, { key: 'Enter' })
    expect(view.changes[view.changes.length - 1]).toEqual({
      op: 'contains',
      value: '/api/v2',
    })
    expect(view.done()).toBe(1)
  })

  test('Enter that confirms an IME composition neither applies nor closes', async () => {
    const view = edit('path')
    const input = view.getByLabelText('Path')
    fireEvent.change(input, { target: { value: 'にほん' } })
    fireEvent.keyDown(input, { key: 'Enter', isComposing: true })
    expect(view.changes).toEqual([])
    expect(view.done()).toBe(0)
    // The pause still applies it.
    await waitFor(() =>
      expect(view.changes).toEqual([{ op: 'contains', value: 'にほん' }])
    )
  })

  test('unmounting does not apply what is pending', async () => {
    const view = edit('path')
    fireEvent.change(view.getByLabelText('Path'), {
      target: { value: '/abandoned' },
    })
    view.unmount()
    await new Promise((resolve) => setTimeout(resolve, 40))
    expect(view.changes).toEqual([])
  })

  test('switching the operator moves the value to the other param', () => {
    const view = edit('path', { value: { op: 'contains', value: '/api' } })
    fireEvent.click(view.getByRole('radio', { name: 'is' }))
    expect(view.changes).toEqual([{ op: 'is', value: '/api' }])
  })
})

describe('number', () => {
  test('rejects a value out of range and applies a common value on click', async () => {
    const view = edit('status_code')
    const input = view.getByLabelText('Status code')
    fireEvent.change(input, { target: { value: '700' } })
    expect(
      view.getByText('Enter a whole number from 100 to 599.')
    ).toBeDefined()
    await new Promise((resolve) => setTimeout(resolve, 40))
    expect(view.changes).toEqual([])
    fireEvent.click(view.getByRole('button', { name: /500/ }))
    expect(view.changes).toEqual([500])
  })
})

describe('number range', () => {
  test('converts the chosen unit into the API unit', () => {
    const view = edit('response_time')
    fireEvent.click(view.getByRole('radio', { name: 's' }))
    const min = view.getByLabelText(/Minimum response time/)
    fireEvent.change(min, { target: { value: '1.5' } })
    expect(view.getByText('At least 1.5 s')).toBeDefined()
    fireEvent.keyDown(min, { key: 'Enter' })
    expect(view.changes).toEqual([{ min: 1500 }])
  })

  test('a minimum above the maximum shows an error and applies nothing', async () => {
    const view = edit('response_time')
    fireEvent.change(view.getByLabelText(/Minimum response time/), {
      target: { value: '900' },
    })
    fireEvent.change(view.getByLabelText(/Maximum response time/), {
      target: { value: '100' },
    })
    expect(view.getByRole('alert').textContent).toBe(
      'The minimum is above the maximum.'
    )
    await new Promise((resolve) => setTimeout(resolve, 40))
    expect(view.changes).toEqual([])
  })

  test('bounds are compared as typed, before rounding to the API unit', async () => {
    const view = edit('response_time')
    // 1.4 and 1.3 ms both round to 1; the reversed range must still fail.
    fireEvent.change(view.getByLabelText(/Minimum response time/), {
      target: { value: '1.4' },
    })
    fireEvent.change(view.getByLabelText(/Maximum response time/), {
      target: { value: '1.3' },
    })
    expect(view.getByRole('alert').textContent).toBe(
      'The minimum is above the maximum.'
    )
    await new Promise((resolve) => setTimeout(resolve, 40))
    expect(view.changes).toEqual([])
  })

  test('a value in whole seconds opens in seconds', () => {
    const view = edit('response_time', { value: { max: 2000 } })
    expect(
      (view.getByLabelText(/Maximum response time \(s\)/) as HTMLInputElement)
        .value
    ).toBe('2')
  })
})

describe('boolean', () => {
  test('offers both sides by their own labels', () => {
    const view = edit('is_bot', { value: true })
    // Buttons that apply at once, not radios: no arrow-key contract to keep.
    expect(view.queryByRole('radio')).toBeNull()
    expect(
      view
        .getByRole('button', { name: 'Bots only' })
        .getAttribute('aria-pressed')
    ).toBe('true')
    fireEvent.click(view.getByRole('button', { name: 'No bots' }))
    expect(view.changes).toEqual([false])
    expect(view.done()).toBe(1)
  })
})
