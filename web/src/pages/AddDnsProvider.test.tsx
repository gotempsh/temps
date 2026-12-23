// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { AddDnsProvider } from './AddDnsProvider'

installBrowserWindow()
afterEach(cleanup)

function renderWizard(provider: string) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <BreadcrumbProvider>
        <MemoryRouter
          initialEntries={[`/dns-providers/add?provider=${provider}`]}
        >
          <AddDnsProvider />
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
}

test('a record scope that is not a domain stops the wizard at the step it was typed in', async () => {
  const view = renderWizard('cloudflare')
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  fireEvent.change(await view.findByLabelText(/^Name/), {
    target: { value: 'Cloudflare (example)' },
  })
  fireEvent.change(view.getByLabelText(/Only manage records under/), {
    target: { value: 'apps.example.com, not a domain' },
  })
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  expect(
    await view.findByText(/Not a domain like apps\.example\.com/)
  ).toBeTruthy()
  expect(view.queryByLabelText(/API token/i)).toBeNull()

  fireEvent.change(view.getByLabelText(/Only manage records under/), {
    target: { value: 'apps.example.com' },
  })
  fireEvent.click(view.getByRole('button', { name: /Next/ }))
  await waitFor(() => expect(view.queryByLabelText(/API token/i)).toBeTruthy())
})

test('a Namecheap provider says why it cannot be limited to a scope', async () => {
  const view = renderWizard('namecheap')
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  expect(
    await view.findByText(/can only rewrite every record in a zone at once/)
  ).toBeTruthy()
  expect(view.queryByLabelText(/Only manage records under/)).toBeNull()
})

test('a deSEC provider can be limited to a record scope, checked at the step it is typed in', async () => {
  const view = renderWizard('desec')
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  fireEvent.change(await view.findByLabelText(/^Name/), {
    target: { value: 'deSEC (example)' },
  })
  fireEvent.change(view.getByLabelText(/Only manage records under/), {
    target: { value: 'not a domain' },
  })
  fireEvent.click(view.getByRole('button', { name: /Next/ }))

  expect(
    await view.findByText(/Not a domain like apps\.example\.com/)
  ).toBeTruthy()
  expect(view.queryByLabelText(/deSEC API token/)).toBeNull()

  fireEvent.change(view.getByLabelText(/Only manage records under/), {
    target: { value: 'apps.example.com' },
  })
  fireEvent.click(view.getByRole('button', { name: /Next/ }))
  await waitFor(() =>
    expect(view.queryByLabelText(/deSEC API token/)).toBeTruthy()
  )
})
