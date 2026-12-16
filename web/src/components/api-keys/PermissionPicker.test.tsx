// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { useState } from 'react'
import { cleanup, fireEvent, render } from '@testing-library/react'
import type { PermissionInfo } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { PermissionPicker } from './PermissionPicker'

installBrowserWindow()
afterEach(cleanup)

// A catalogue the size of the real one: 12 domains of 10 permissions.
const ACTIONS = ['read', 'write', 'create', 'delete', 'execute']
const CATALOGUE: PermissionInfo[] = Array.from({ length: 12 }, (_, d) =>
  Array.from({ length: 10 }, (_, a) => ({
    category: `Domain ${String(d).padStart(2, '0')}`,
    name: `domain${d}:${ACTIONS[a % ACTIONS.length]}${a}`,
    description: `Permission ${a} of domain ${d}`,
  }))
).flat()

function Harness({ initial = [] as string[] }) {
  const [selected, setSelected] = useState(new Set(initial))
  return (
    <PermissionPicker
      permissions={CATALOGUE}
      selected={selected}
      onChange={setSelected}
      hiddenCount={3}
    />
  )
}

const summary = (view: ReturnType<typeof render>) =>
  view.getByTestId('permission-summary').textContent

test('shows a running count of what is selected and what is hidden', () => {
  const view = render(<Harness initial={['domain0:read0', 'domain1:read0']} />)
  expect(summary(view)).toBe('2 of 120 selected · 3 above your role hidden')
})

test('groups start collapsed, except those holding a selection', () => {
  const view = render(<Harness initial={['domain3:read0']} />)
  const open = view.getByRole('button', { name: /^Domain 03/ })
  const closed = view.getByRole('button', { name: /^Domain 04/ })
  expect(open.getAttribute('aria-expanded')).toBe('true')
  expect(closed.getAttribute('aria-expanded')).toBe('false')
  expect(view.queryByText('domain4:read0')).toBeNull()
  fireEvent.click(closed)
  expect(view.getByText('domain4:read0')).toBeTruthy()
})

test('a group the user opened stays open when its first permission is selected', () => {
  const view = render(<Harness />)
  const group = view.getByRole('button', { name: /^Domain 04/ })
  fireEvent.click(group)
  expect(group.getAttribute('aria-expanded')).toBe('true')
  fireEvent.click(view.getByText('domain4:read0'))
  expect(summary(view)).toContain('1 of 120 selected')
  expect(
    view
      .getByRole('button', { name: /^Domain 04/ })
      .getAttribute('aria-expanded')
  ).toBe('true')
})

test('a search opens a matching group the user had closed', () => {
  const view = render(<Harness initial={['domain3:read0']} />)
  const group = view.getByRole('button', { name: /^Domain 03/ })
  fireEvent.click(group)
  expect(group.getAttribute('aria-expanded')).toBe('false')
  fireEvent.change(view.getByLabelText('Search permissions'), {
    target: { value: 'domain3:read' },
  })
  expect(
    view
      .getByRole('button', { name: /^Domain 03/ })
      .getAttribute('aria-expanded')
  ).toBe('true')
})

test('All and None select and clear one group only', () => {
  const view = render(<Harness />)
  fireEvent.click(view.getByLabelText('Select all Domain 05 permissions'))
  expect(summary(view)).toContain('10 of 120 selected')
  expect(view.getByRole('button', { name: /^Domain 05.*10\/10/ })).toBeTruthy()

  fireEvent.click(view.getByLabelText('Select all Domain 06 permissions'))
  fireEvent.click(view.getByLabelText('Clear Domain 05 permissions'))
  expect(summary(view)).toContain('10 of 120 selected')
  expect(view.getByRole('button', { name: /^Domain 06.*10\/10/ })).toBeTruthy()
})

test('search narrows to matches, opens their groups, and All applies to what is shown', () => {
  const view = render(<Harness />)
  fireEvent.change(view.getByLabelText('Search permissions'), {
    target: { value: 'domain7:write' },
  })
  expect(view.getAllByRole('button', { expanded: true })).toHaveLength(1)
  expect(view.getByText('domain7:write1')).toBeTruthy()
  expect(view.queryByText('domain7:read0')).toBeNull()
  fireEvent.click(view.getByLabelText('Select all Domain 07 permissions'))
  // Only the two shown write permissions of the group.
  expect(summary(view)).toContain('2 of 120 selected')

  fireEvent.change(view.getByLabelText('Search permissions'), {
    target: { value: 'no-such-permission' },
  })
  expect(view.getByText(/No permissions match/)).toBeTruthy()
})
