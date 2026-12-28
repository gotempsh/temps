// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import type { ApiAccessForm } from '@/lib/deployment-api-access'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { useState } from 'react'
import { ProjectApiAccessOption } from './ProjectApiAccessOption'

installBrowserWindow()
afterEach(cleanup)

function renderOption(instanceDefault: string) {
  mockApi({
    'GET /projects/cloudflare-capability': () =>
      jsonResponse({
        configured: false,
        default_enabled: false,
        bunny_configured: false,
        bunny_default_enabled: false,
        default_deployment_api_access: instanceDefault,
      }),
  })
  const chosen: ApiAccessForm[] = []
  function Form() {
    const [value, setValue] = useState<ApiAccessForm>()
    return (
      <ProjectApiAccessOption
        value={value}
        onChange={(next) => {
          chosen.push(next)
          setValue(next)
        }}
      />
    )
  }
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <Form />
    </QueryClientProvider>
  )
  return { view, chosen }
}

test('a new project starts without access, and features are granted one by one', async () => {
  const { view, chosen } = renderOption('none')
  const none = await view.findByLabelText('No access')
  expect(none.getAttribute('data-state')).toBe('checked')
  // Nothing is sent until somebody chooses: the server applies its default.
  expect(chosen).toEqual([])

  fireEvent.click(view.getByLabelText('Chosen features'))
  await view.findByText('Choose at least one feature.')
  fireEvent.click(view.getByLabelText('Feature flags'))
  fireEvent.click(view.getByLabelText('Source maps'))
  expect(chosen[chosen.length - 1]).toEqual({
    mode: 'features',
    features: ['flags', 'source_maps'],
  })
  expect(view.queryByText('Choose at least one feature.')).toBeNull()
})

test("shows the instance's own default", async () => {
  const { view, chosen } = renderOption('full')
  await waitFor(() =>
    expect(view.getByLabelText('Full access').getAttribute('data-state')).toBe(
      'checked'
    )
  )
  expect(chosen).toEqual([])
})
