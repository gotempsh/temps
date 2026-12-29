// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { UserResponse } from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { SampleDeployCard } from './SampleDeployCard'

installBrowserWindow()

const happyDom = (globalThis as { happyDOM?: { setURL(url: string): void } })
  .happyDOM

afterEach(() => {
  cleanup()
  happyDom?.setURL('http://localhost/')
})

/** The card on a fresh instance, opened from another computer. */
async function deployFromAnotherComputer(saved: () => Response) {
  happyDom?.setURL('http://192.168.1.20:8080/projects')
  let answerSettings = () => {}
  const settingsRead = new Promise<void>((resolve) => {
    answerSettings = resolve
  })
  const done: string[] = []
  const settings = {
    preview_domain: 'localho.st',
    external_url: null,
    revision: 'a',
    letsencrypt: { email: null, environment: 'production' },
  }
  const api = mockApi({
    'GET /nodes/capability': () =>
      jsonResponse({ schedulable: true, can_manage_nodes: true }),
    'GET /settings': async () => {
      await settingsRead
      return jsonResponse(settings)
    },
    'PUT /settings': async (request) => {
      const body = (await request.json()) as { preview_domain: string }
      // The save takes a moment: the sample must not overtake it.
      await new Promise((resolve) => setTimeout(resolve, 30))
      done.push(`named under ${body.preview_domain}`)
      return saved()
    },
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'POST /projects': () => {
      done.push('created')
      return jsonResponse({ id: 7, slug: 'hello' })
    },
    'GET /projects/7/environments': () => jsonResponse([]),
  })
  const started: string[] = []
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({
          defaultOptions: { queries: { retry: false, retryDelay: 1 } },
        })
      }
    >
      <AuthContext.Provider
        value={{
          user: { id: 1, role: 'admin' } as unknown as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter>
          <SampleDeployCard
            onStarted={(result) => started.push(result.projectSlug)}
          />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  await waitFor(() => expect(api.called('GET', '/settings')).toBe(true))
  // Not before it is known where the sample will open.
  expect(view.queryByRole('button', { name: 'Deploy sample app' })).toBeNull()
  answerSettings()
  const button = await view.findByRole('button', { name: 'Deploy sample app' })
  expect(view.getByText('192-168-1-20.sslip.io')).toBeTruthy()
  fireEvent.click(button)
  await waitFor(() => expect(started).toEqual(['hello']))
  return done
}

test('from another computer apps are named on the network before the sample is created', async () => {
  const done = await deployFromAnotherComputer(() =>
    jsonResponse({ message: 'ok', revision: 'b' })
  )
  expect(done).toEqual(['named under 192-168-1-20.sslip.io', 'created'])
})

test('an address that could not be saved does not hold the sample back', async () => {
  const done = await deployFromAnotherComputer(() =>
    jsonResponse({ title: 'Unavailable' }, 503)
  )
  expect(done).toContain('created')
})
