// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, test } from 'bun:test'
import { cleanup, fireEvent, render } from '@testing-library/react'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { installBrowserWindow } from '@/test/dom'
import { MajorUpgradeMenuItem } from './MajorUpgradeMenuItem'

installBrowserWindow()
afterEach(cleanup)

type Service = Parameters<typeof MajorUpgradeMenuItem>[0]['service']

function renderItem(service: Service) {
  const onSelect = mock(() => {})
  const view = render(
    <DropdownMenu open>
      <DropdownMenuTrigger>Actions</DropdownMenuTrigger>
      <DropdownMenuContent>
        <MajorUpgradeMenuItem service={service} onSelect={onSelect} />
      </DropdownMenuContent>
    </DropdownMenu>
  )
  const item = view.queryByRole('menuitem', { name: /Major Version Upgrade/ })
  return { item, onSelect }
}

test('a cluster shows why its major version cannot be upgraded', () => {
  for (const node_id of [null, 3]) {
    const { item, onSelect } = renderItem({
      service_type: 'postgres',
      topology: 'cluster',
      node_id,
    })
    expect(item?.getAttribute('aria-disabled')).toBe('true')
    expect(item?.textContent).toContain('Not available for clusters')
    expect(item?.textContent).toContain('pg_dump')
    fireEvent.click(item!)
    expect(onSelect).not.toHaveBeenCalled()
    cleanup()
  }
})

test('a standalone service opens the major upgrade', () => {
  const { item, onSelect } = renderItem({
    service_type: 'postgres',
    topology: 'standalone',
  })
  expect(item?.getAttribute('aria-disabled')).toBeNull()
  expect(item?.textContent).toBe('Major Version Upgrade…')
  fireEvent.click(item!)
  expect(onSelect).toHaveBeenCalledTimes(1)
})

test('services it does not apply to do not show it', () => {
  for (const service of [
    { service_type: 'redis', topology: 'standalone' },
    { service_type: 'postgres', topology: 'standalone', node_id: 3 },
  ] satisfies Service[]) {
    expect(renderItem(service).item).toBeNull()
    cleanup()
  }
})
