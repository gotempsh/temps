// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { useState } from 'react'
import { MemoryRouter, useLocation, useNavigate } from 'react-router'
import { installBrowserWindow } from '../../../../src/test/dom'
import { FilterBar } from './filter-bar'
import { defineFilters } from './schema'
import { exampleFilters as schema } from './test-schema'
import { useFilterState } from './use-filter-state'

installBrowserWindow()
afterEach(cleanup)

// happy-dom exposes its controls on the window; the DOM lib does not type them.
const happyDOM = () =>
  (
    window as unknown as {
      happyDOM?: { setViewport(viewport: { width: number }): void }
    }
  ).happyDOM

function Bar({ debounceMs = 300 }: { debounceMs?: number }) {
  const state = useFilterState(schema, { dropParams: ['filters'], debounceMs })
  const location = useLocation()
  const navigate = useNavigate()
  return (
    <>
      <FilterBar
        schema={schema}
        state={state}
        noun="requests"
        optionSources={{
          service: { options: [{ value: '12', label: 'web' }] },
        }}
        disabledFields={{
          environment: state.values.service
            ? undefined
            : 'Choose a service first',
        }}
        timeRange={<span>Last hour</span>}
      />
      <output data-testid="search">{location.search}</output>
      <button type="button" onClick={() => void navigate(-1)}>
        History back
      </button>
    </>
  )
}

function mount(
  initial: string | string[] = '/',
  props: { debounceMs?: number } = {}
) {
  const entries = Array.isArray(initial) ? initial : [initial]
  const view = render(
    <MemoryRouter initialEntries={entries} initialIndex={entries.length - 1}>
      <Bar {...props} />
    </MemoryRouter>
  )
  const search = () =>
    new URLSearchParams(view.getByTestId('search').textContent ?? '')
  return { ...view, search }
}

async function openAddMenu(view: ReturnType<typeof mount>) {
  fireEvent.click(view.getByRole('button', { name: 'Filter' }))
  return view.findByPlaceholderText('Filter by…')
}

test('add: type part of a field name, Enter, pick an option; the chip and the param appear', async () => {
  const view = mount('/?page=3&custom=keep')
  const input = await openAddMenu(view)
  fireEvent.change(input, { target: { value: 'meth' } })
  expect(view.queryByRole('option', { name: 'Path' })).toBeNull()
  fireEvent.keyDown(input, { key: 'Enter' })
  fireEvent.click(await view.findByRole('option', { name: /DELETE/ }))
  await waitFor(() => expect(view.search().get('method')).toBe('DELETE'))
  expect(view.search().has('page')).toBe(false)
  expect(view.search().get('custom')).toBe('keep')
  expect(
    view.getByRole('group', { name: 'Method filter' }).textContent
  ).toContain('Method: DELETE')
})

test('add by value shortcut: typing an option offers the finished filter', async () => {
  const view = mount()
  const input = await openAddMenu(view)
  fireEvent.change(input, { target: { value: 'dele' } })
  const shortcut = await view.findByRole('option', { name: /Method: DELETE/ })
  fireEvent.click(shortcut)
  await waitFor(() => expect(view.search().get('method')).toBe('DELETE'))
  expect(view.queryByPlaceholderText('Filter by…')).toBeNull()
})

test('edit: a chip opens its editor with the current value and a change updates chip and URL', async () => {
  const view = mount('/?response_time_min=500')
  const chip = view.getByRole('group', { name: 'Response time filter' })
  expect(chip.textContent).toContain('Response time ≥ 500 ms')
  fireEvent.click(
    view.getByRole('button', { name: 'Edit Response time filter' })
  )
  const min = (await view.findByLabelText(
    /Minimum response time/
  )) as HTMLInputElement
  expect(min.value).toBe('500')
  const max = view.getByLabelText(/Maximum response time/)
  fireEvent.change(max, { target: { value: '2000' } })
  fireEvent.keyDown(max, { key: 'Enter' })
  await waitFor(() =>
    expect(view.search().get('response_time_max')).toBe('2000')
  )
  await waitFor(() =>
    expect(
      view.getByRole('group', { name: 'Response time filter' }).textContent
    ).toContain('500 ms – 2 s')
  )
})

test('remove: × removes the chip and param, focus moves to the next chip, then to Filter', async () => {
  const view = mount('/?method=GET&status_code=500')
  fireEvent.click(view.getByRole('button', { name: 'Remove Method filter' }))
  await waitFor(() => expect(view.search().has('method')).toBe(false))
  await waitFor(() =>
    expect(document.activeElement).toBe(
      view.getByRole('button', { name: 'Edit Status code filter' })
    )
  )
  // Delete on the focused chip removes it too.
  fireEvent.keyDown(document.activeElement!, { key: 'Delete' })
  await waitFor(() => expect(view.search().has('status_code')).toBe(false))
  await waitFor(() =>
    expect(document.activeElement).toBe(
      view.getByRole('button', { name: 'Filter' })
    )
  )
  expect(view.queryByRole('group', { name: 'Active filters' })).toBeNull()
})

test('clear: removes every filter, preset and the search, keeps the time range and other params', async () => {
  const view = mount(
    '/?method=POST&is_bot=true&path=%2Fapi&status_code=500&time_range=7d&custom=keep&page=2'
  )
  expect(
    (view.getByRole('searchbox', { name: 'Search path' }) as HTMLInputElement)
      .value
  ).toBe('/api')
  fireEvent.click(view.getByRole('button', { name: 'Clear all' }))
  await waitFor(() =>
    expect(view.search().toString()).toBe('time_range=7d&custom=keep')
  )
  await waitFor(() =>
    expect(
      (view.getByRole('searchbox', { name: 'Search path' }) as HTMLInputElement)
        .value
    ).toBe('')
  )
  expect(view.queryByRole('button', { name: 'Clear all' })).toBeNull()
})

test('Clear all is absent without filters', () => {
  const view = mount('/?time_range=7d')
  expect(view.queryByRole('button', { name: 'Clear all' })).toBeNull()
})

test('a preset toggles its param and aria-pressed without a duplicate chip; another value shows a chip', async () => {
  const view = mount()
  const bots = view.getByRole('button', { name: 'Bots' })
  expect(bots.getAttribute('aria-pressed')).toBe('false')
  fireEvent.click(bots)
  await waitFor(() => expect(view.search().get('is_bot')).toBe('true'))
  expect(
    view.getByRole('button', { name: 'Bots' }).getAttribute('aria-pressed')
  ).toBe('true')
  expect(view.queryByRole('group', { name: 'Bots filter' })).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Bots' }))
  await waitFor(() => expect(view.search().has('is_bot')).toBe(false))
  cleanup()

  const other = mount('/?is_bot=false')
  expect(
    other.getByRole('button', { name: 'Bots' }).getAttribute('aria-pressed')
  ).toBe('false')
  expect(
    other.getByRole('group', { name: 'Bots filter' }).textContent
  ).toContain('No bots')
})

test('typed search is debounced: no write before the pause, one after, and Enter flushes', async () => {
  const view = mount('/?page=2', { debounceMs: 80 })
  const box = view.getByRole('searchbox', { name: 'Search path' })
  fireEvent.change(box, { target: { value: '/che' } })
  fireEvent.change(box, { target: { value: '/checkout' } })
  expect(view.search().has('path')).toBe(false)
  await waitFor(() => expect(view.search().get('path')).toBe('/checkout'))
  expect(view.search().has('page')).toBe(false)

  fireEvent.change(box, { target: { value: '/cart' } })
  fireEvent.keyDown(box, { key: 'Enter' })
  await act(async () => {})
  expect(view.search().get('path')).toBe('/cart')
})

// A list that can only be searched: the box is the whole filter.
const searchOnly = defineFilters({
  groups: ['Subject'],
  fields: [
    {
      id: 'q',
      label: 'Name',
      group: 'Subject',
      kind: 'text',
      operators: { contains: 'q' },
    },
  ],
  search: {
    field: 'q',
    operator: 'contains',
    placeholder: 'Search names…',
    maxLength: 64,
  },
})

function SearchOnlyBar() {
  const state = useFilterState(searchOnly, { debounceMs: 20 })
  const location = useLocation()
  return (
    <>
      <FilterBar schema={searchOnly} state={state} noun="names" />
      <output data-testid="search">{location.search}</output>
    </>
  )
}

test('a schema with only its search shows no Filter menu, on a desktop or a phone, and still searches', async () => {
  const view = render(
    <MemoryRouter initialEntries={['/?page=4&state=active']}>
      <SearchOnlyBar />
    </MemoryRouter>
  )
  expect(view.queryByRole('button', { name: /^Filters?/ })).toBeNull()
  const box = view.getByRole('searchbox', { name: 'Search names' })
  // The box stops at the length the schema says the endpoint accepts.
  expect(box.getAttribute('maxlength')).toBe('64')
  fireEvent.change(box, { target: { value: 'web' } })
  const search = () =>
    new URLSearchParams(view.getByTestId('search').textContent ?? '')
  await waitFor(() => expect(search().get('q')).toBe('web'))
  expect(search().has('page')).toBe(false)
  expect(search().get('state')).toBe('active')
  // The search is not a chip: emptying the box is how it is removed.
  expect(view.queryByRole('group', { name: 'Name filter' })).toBeNull()
  expect(view.queryByRole('button', { name: 'Clear all' })).toBeNull()
  fireEvent.change(view.getByRole('searchbox', { name: 'Search names' }), {
    target: { value: '' },
  })
  await waitFor(() => expect(search().has('q')).toBe(false))
  view.unmount()

  const width = window.innerWidth
  happyDOM()?.setViewport({ width: 390 })
  try {
    const phone = render(
      <MemoryRouter>
        <SearchOnlyBar />
      </MemoryRouter>
    )
    phone.getByRole('searchbox', { name: 'Search names' })
    expect(phone.queryByRole('button', { name: /^Filters?/ })).toBeNull()
  } finally {
    happyDOM()?.setViewport({ width })
  }
})

test('a disabled field is listed with its reason and does not open', async () => {
  const view = mount()
  await openAddMenu(view)
  const option = await view.findByRole('option', { name: /Environment/ })
  expect(option.textContent).toContain('Choose a service first')
  expect(option.getAttribute('aria-disabled')).toBe('true')
  fireEvent.click(option)
  expect(view.getByPlaceholderText('Filter by…')).toBeDefined()
})

test('a parent change clears its dependent field in the same navigation', async () => {
  const view = mount('/?project_id=12&environment_id=3')
  expect(
    view.getByRole('group', { name: 'Service filter' }).textContent
  ).toContain('Service: web')
  fireEvent.click(view.getByRole('button', { name: 'Remove Service filter' }))
  await waitFor(() => expect(view.search().toString()).toBe(''))
})

test('a flag is added from the menu and its chip has only ×', async () => {
  const view = mount('/?filters=open')
  const input = await openAddMenu(view)
  fireEvent.change(input, { target: { value: 'monitor' } })
  fireEvent.click(await view.findByRole('option', { name: 'Exclude monitor' }))
  await waitFor(() =>
    expect(view.search().get('exclude_synthetic')).toBe('true')
  )
  // The legacy panel parameter is dropped at the first write.
  expect(view.search().has('filters')).toBe(false)
  const chip = view.getByRole('group', { name: 'Exclude monitor filter' })
  expect(chip.textContent).toContain('Monitor excluded')
  expect(within(chip).getAllByRole('button')).toHaveLength(1)
})

test('accessible names: the chip group, edit and remove buttons, and the live count', async () => {
  const view = mount('/?method=GET&status_code=500&is_bot=true')
  expect(view.getByRole('group', { name: 'Active filters' })).toBeDefined()
  expect(view.getByRole('button', { name: 'Edit Method filter' })).toBeDefined()
  expect(
    view.getByRole('button', { name: 'Remove Method filter' })
  ).toBeDefined()
  expect(view.getByText('3 filters applied').getAttribute('aria-live')).toBe(
    'polite'
  )
})

test('mobile: "Filters · N" opens the sheet, and add, edit and remove work inside it', async () => {
  const width = window.innerWidth
  happyDOM()?.setViewport({ width: 390 })
  try {
    const view = mount('/?method=GET')
    fireEvent.click(view.getByRole('button', { name: 'Filters · 1' }))
    const sheet = await view.findByRole('dialog')
    // Edit the active filter from its row.
    fireEvent.click(
      within(sheet).getByRole('button', { name: 'Edit Method filter' })
    )
    fireEvent.click(
      await within(sheet).findByRole('option', { name: /DELETE/ })
    )
    await waitFor(() => expect(view.search().get('method')).toBe('DELETE'))
    // Back on the list: add a field.
    fireEvent.click(await within(sheet).findByRole('option', { name: 'Bots' }))
    fireEvent.click(
      await within(sheet).findByRole('button', { name: 'No bots' })
    )
    await waitFor(() => expect(view.search().get('is_bot')).toBe('false'))
    // Remove from its row.
    fireEvent.click(
      await within(sheet).findByRole('button', { name: 'Remove Method filter' })
    )
    await waitFor(() => expect(view.search().has('method')).toBe(false))
  } finally {
    happyDOM()?.setViewport({ width })
  }
})

test('mobile: past three chips the rest fold into "+N more"', () => {
  const width = window.innerWidth
  happyDOM()?.setViewport({ width: 390 })
  try {
    const view = mount(
      '/?method=GET&status_code=500&is_bot=false&exclude_synthetic=true&activity=all'
    )
    expect(view.getByRole('button', { name: '+2 more' })).toBeDefined()
    expect(
      view.queryByRole('group', { name: 'Include inactive filter' })
    ).toBeNull()
  } finally {
    happyDOM()?.setViewport({ width })
  }
})

const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

test('removing a chip while its editor holds a typed value keeps it removed', async () => {
  const view = mount('/?status_code=200')
  fireEvent.click(view.getByRole('button', { name: 'Edit Status code filter' }))
  const box = await view.findByRole('textbox', { name: 'Status code' })
  fireEvent.change(box, { target: { value: '500' } })
  fireEvent.click(
    view.getByRole('button', { name: 'Remove Status code filter' })
  )
  await pause(400)
  expect(view.search().has('status_code')).toBe(false)
})

test('Clear all drops a value typed in an open editor', async () => {
  const view = mount('/?status_code=200&method=GET')
  fireEvent.click(view.getByRole('button', { name: 'Edit Status code filter' }))
  const box = await view.findByRole('textbox', { name: 'Status code' })
  fireEvent.change(box, { target: { value: '500' } })
  fireEvent.click(view.getByRole('button', { name: 'Clear all' }))
  await pause(400)
  expect(view.search().toString()).toBe('')
})

test('dismissing an editor applies what was typed at once', async () => {
  const view = mount('/?status_code=200')
  fireEvent.click(view.getByRole('button', { name: 'Edit Status code filter' }))
  const box = await view.findByRole('textbox', { name: 'Status code' })
  fireEvent.change(box, { target: { value: '404' } })
  fireEvent.keyDown(box, { key: 'Escape' })
  await waitFor(() => expect(view.search().get('status_code')).toBe('404'))
})

test('a preset chosen while the search waits survives the search write', async () => {
  const view = mount('/', { debounceMs: 100 })
  fireEvent.change(view.getByRole('searchbox', { name: 'Search path' }), {
    target: { value: '/api' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Bots' }))
  await waitFor(() => expect(view.search().get('is_bot')).toBe('true'))
  await waitFor(() => expect(view.search().get('path')).toBe('/api'))
  expect(view.search().get('is_bot')).toBe('true')
})

test('Back while the search waits drops the abandoned text', async () => {
  const view = mount(['/?method=GET', '/?method=POST'], { debounceMs: 100 })
  fireEvent.change(view.getByRole('searchbox', { name: 'Search path' }), {
    target: { value: '/abandoned' },
  })
  fireEvent.click(view.getByRole('button', { name: 'History back' }))
  await waitFor(() => expect(view.search().get('method')).toBe('GET'))
  await pause(250)
  expect(view.search().get('method')).toBe('GET')
  expect(view.search().has('path')).toBe(false)
})

test('Clear all empties the search box at once, even before its text was written', async () => {
  const view = mount('/?method=GET&time_range=7d')
  const box = view.getByRole('searchbox', {
    name: 'Search path',
  }) as HTMLInputElement
  fireEvent.change(box, { target: { value: '/api' } })
  fireEvent.click(view.getByRole('button', { name: 'Clear all' }))
  await waitFor(() => expect(box.value).toBe(''))
  await pause(400)
  expect(view.search().toString()).toBe('time_range=7d')
})

test('crossing the phone breakpoint applies what an open editor holds', async () => {
  const width = window.innerWidth
  try {
    const view = mount('/?status_code=200')
    fireEvent.click(
      view.getByRole('button', { name: 'Edit Status code filter' })
    )
    const box = await view.findByRole('textbox', { name: 'Status code' })
    fireEvent.change(box, { target: { value: '404' } })
    act(() => happyDOM()?.setViewport({ width: 390 }))
    await waitFor(() => expect(view.search().get('status_code')).toBe('404'))
  } finally {
    happyDOM()?.setViewport({ width })
  }
})

function LeavingPage() {
  const [shown, setShown] = useState(true)
  const location = useLocation()
  return (
    <>
      {shown ? <Bar /> : null}
      <output data-testid="page-search">{location.search}</output>
      <button type="button" onClick={() => setShown(false)}>
        Leave page
      </button>
    </>
  )
}

test('a page that goes away with an editor open writes nothing', async () => {
  const view = render(
    <MemoryRouter initialEntries={['/?status_code=200']}>
      <LeavingPage />
    </MemoryRouter>
  )
  fireEvent.click(view.getByRole('button', { name: 'Edit Status code filter' }))
  const box = await view.findByRole('textbox', { name: 'Status code' })
  fireEvent.change(box, { target: { value: '404' } })
  fireEvent.click(view.getByRole('button', { name: 'Leave page' }))
  await pause(400)
  expect(view.getByTestId('page-search').textContent).toBe('?status_code=200')
})

test('Back to an entry with the same search puts its text back at once', async () => {
  const view = mount(['/?path=%2Fa&method=GET', '/?path=%2Fa&method=POST'], {
    debounceMs: 100,
  })
  const box = view.getByRole('searchbox', {
    name: 'Search path',
  }) as HTMLInputElement
  fireEvent.change(box, { target: { value: '/abandoned' } })
  fireEvent.click(view.getByRole('button', { name: 'History back' }))
  await waitFor(() => expect(view.search().get('method')).toBe('GET'))
  await pause(50)
  expect(box.value).toBe('/a')
  await pause(250)
  expect(view.search().get('path')).toBe('/a')
})

test('Back while a chip editor waits drops its value instead of writing it over the restored view', async () => {
  const view = mount(['/', '/?status_code=200'])
  fireEvent.click(view.getByRole('button', { name: 'Edit Status code filter' }))
  const box = await view.findByRole('textbox', { name: 'Status code' })
  fireEvent.change(box, { target: { value: '404' } })
  fireEvent.click(view.getByRole('button', { name: 'History back' }))
  await waitFor(() => expect(view.search().has('status_code')).toBe(false))
  await pause(400)
  expect(view.search().toString()).toBe('')
})

test('Back to an entry with the same value puts the open editor back to it', async () => {
  const view = mount(['/?status_code=200', '/?status_code=200&method=GET'])
  fireEvent.click(view.getByRole('button', { name: 'Edit Status code filter' }))
  const box = await view.findByRole('textbox', { name: 'Status code' })
  fireEvent.change(box, { target: { value: '404' } })
  fireEvent.click(view.getByRole('button', { name: 'History back' }))
  await waitFor(() => expect(view.search().has('method')).toBe(false))
  const restored = (await view.findByRole('textbox', {
    name: 'Status code',
  })) as HTMLInputElement
  expect(restored.value).toBe('200')
  await pause(400)
  expect(view.search().get('status_code')).toBe('200')
})
