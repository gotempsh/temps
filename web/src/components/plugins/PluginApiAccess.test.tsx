// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { afterEach, beforeEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { useState } from 'react'
import { installBrowserWindow } from '@/test/dom'
import {
  emptyPluginGrants,
  type PluginApiPermissionRequest,
  type PluginGrantsValues,
} from '@/lib/plugin-grants'
import { PluginGrantFields } from './PluginGrantFields'

installBrowserWindow()
afterEach(cleanup)

const services = Array.from({ length: 45 }, (_, index) => ({
  id: index + 1,
  name: `service-${index + 1}`,
}))

const requests: PluginApiPermissionRequest[] = [
  {
    permission: 'vulnerability_scans:read',
    reason: 'Lists open findings',
    kind: 'per_project',
  },
  { permission: 'emails:read', reason: 'Counts bounces', kind: 'per_project' },
]

let saved: PluginGrantsValues
beforeEach(() => {
  saved = emptyPluginGrants()
})

function Harness({ disabled }: { disabled?: boolean }) {
  const [value, setValue] = useState(emptyPluginGrants())
  const [search, setSearch] = useState('')
  return (
    <PluginGrantFields
      value={value}
      onChange={(next) => {
        saved = next
        setValue(next)
      }}
      disabled={disabled}
      requested={[]}
      apiRequests={requests}
      services={services.filter((service) => service.name.includes(search))}
      servicesTotal={services.length}
      servicesSearch={search}
      onServicesSearch={setSearch}
    />
  )
}

const reach = (permission: string, name: string) => {
  const group = screen.getByRole('radiogroup', {
    name: `Access: ${permission}`,
  })
  const option = Array.from(group.querySelectorAll('button')).find(
    (button) => button.textContent === name
  )
  if (!option) throw new Error(`${permission} has no ${name}`)
  fireEvent.click(option)
}

test('one permission reaches chosen services, another every service, and each is taken away on its own', () => {
  render(<Harness />)
  reach('Read vulnerability scans', 'Chosen services')
  // Chosen, with nothing chosen yet: the list is open to choose from.
  expect(screen.getByText('No service chosen yet.')).toBeTruthy()
  fireEvent.click(screen.getByLabelText('service-1'))

  // One past the first ones is found by name, and the choice before stays.
  fireEvent.change(screen.getByLabelText('Search services'), {
    target: { value: 'service-45' },
  })
  fireEvent.click(screen.getByLabelText('service-45'))
  expect(screen.getByText('2 services chosen.')).toBeTruthy()

  reach('Read emails', 'All services')
  // Only one list is open at a time.
  expect(screen.queryByLabelText('Search services')).toBeNull()
  expect(saved.api_permissions).toEqual([
    { permission: 'vulnerability_scans:read', project_ids: [1, 45] },
    { permission: 'emails:read', project_ids: null },
  ])

  fireEvent.click(screen.getByText('Choose services'))
  // Opened again unfiltered, with what was found by name still named.
  expect(screen.getByLabelText('service-45')).toBeTruthy()
  // What was chosen comes first, however many others there are.
  expect(
    screen
      .getAllByRole('checkbox')
      .slice(0, 3)
      .map(
        (box) => document.querySelector(`label[for="${box.id}"]`)?.textContent
      )
  ).toEqual(['service-1', 'service-45', 'service-2'])
  fireEvent.click(screen.getByLabelText('service-1'))
  expect(saved.api_permissions[0]?.project_ids).toEqual([45])

  reach('Read vulnerability scans', 'Off')
  expect(saved.api_permissions).toEqual([
    { permission: 'emails:read', project_ids: null },
  ])
})

test('nothing changes while the permissions are being saved', () => {
  render(<Harness disabled />)
  reach('Read emails', 'All services')
  expect(saved.api_permissions).toEqual([])
})
