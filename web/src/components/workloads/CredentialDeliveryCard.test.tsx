// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import type { ReactNode } from 'react'
import { MemoryRouter } from 'react-router'
import type { CredentialDeliveryStatus } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import {
  canChangeDelivery,
  deliveryChoices,
  fileExample,
  savedToast,
} from './credential-delivery'
import { CredentialDeliveryCard } from './CredentialDeliveryCard'

installBrowserWindow()
afterEach(cleanup)

const settle = () => new Promise((resolve) => setTimeout(resolve, 100))

const ROUTE = '/projects/7/environments/11/credential-delivery'

function status(
  over: Partial<CredentialDeliveryStatus>
): CredentialDeliveryStatus {
  return {
    project_id: 7,
    environment_id: 11,
    mode: 'env',
    file_supported: true,
    unsupported_reason_code: null,
    unsupported_reason: null,
    secrets_dir: '/run/secrets',
    ...over,
  }
}

function view(children: ReactNode) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <MemoryRouter>
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    </MemoryRouter>
  )
}

test('choosing files only and saving sends the mode and shows it selected', async () => {
  let body: unknown = null
  let stored = status({})
  const api = mockApi({
    [`GET ${ROUTE}`]: () => jsonResponse(stored),
    [`PUT ${ROUTE}`]: async (request) => {
      body = await request.json()
      stored = status({ mode: 'file' })
      return jsonResponse(stored)
    },
  })
  const card = view(<CredentialDeliveryCard projectId={7} environmentId={11} />)
  await settle()

  const save = card.getByRole('button', { name: 'Save' })
  expect(save.hasAttribute('disabled'), 'nothing to save yet').toBe(true)
  expect(
    card
      .getByRole('radio', { name: 'Environment variables' })
      .getAttribute('aria-checked')
  ).toBe('true')

  fireEvent.click(card.getByRole('radio', { name: 'Files only' }))
  expect(save.hasAttribute('disabled')).toBe(false)
  expect(card.container.textContent).toContain('Applies to the next deployment')
  fireEvent.click(save)
  await settle()

  expect(body).toEqual({ mode: 'file' })
  expect(
    card.getByRole('radio', { name: 'Files only' }).getAttribute('aria-checked')
  ).toBe('true')
  expect(
    card.getByRole('button', { name: 'Save' }).hasAttribute('disabled'),
    'the saved mode is the current one'
  ).toBe(true)
  api.restore()
})

test('a failed save says why beside Save until it succeeds or the choice changes', async () => {
  let failing = true
  let stored = status({})
  const api = mockApi({
    [`GET ${ROUTE}`]: () => jsonResponse(stored),
    [`PUT ${ROUTE}`]: () => {
      if (failing) {
        return jsonResponse(
          {
            title: 'File Delivery Unavailable',
            detail: "This environment's deployments run in microVMs",
          },
          422
        )
      }
      stored = status({ mode: 'file' })
      return jsonResponse(stored)
    },
  })
  const card = view(<CredentialDeliveryCard projectId={7} environmentId={11} />)
  await settle()

  fireEvent.click(card.getByRole('radio', { name: 'Files only' }))
  fireEvent.click(card.getByRole('button', { name: 'Save' }))
  await settle()
  expect(card.getByRole('alert').textContent).toBe(
    "This environment's deployments run in microVMs"
  )
  expect(
    card.getByRole('button', { name: 'Save' }).hasAttribute('disabled'),
    'the unsaved choice can be tried again'
  ).toBe(false)

  fireEvent.click(card.getByRole('radio', { name: 'Environment variables' }))
  await settle()
  expect(card.queryByRole('alert'), 'another choice clears it').toBeNull()

  fireEvent.click(card.getByRole('radio', { name: 'Files only' }))
  fireEvent.click(card.getByRole('button', { name: 'Save' }))
  await settle()
  expect(card.queryByRole('alert')).not.toBeNull()
  failing = false
  fireEvent.click(card.getByRole('button', { name: 'Save' }))
  await settle()
  expect(card.queryByRole('alert'), 'a save that works clears it').toBeNull()
  api.restore()
})

test('an environment that cannot use files says why instead of hiding the option', async () => {
  const api = mockApi({
    [`GET ${ROUTE}`]: () =>
      jsonResponse(
        status({
          file_supported: false,
          unsupported_reason_code: 'compose_stack',
          unsupported_reason:
            'this is a Docker Compose environment: its compose file decides which variable reaches which service',
        })
      ),
  })
  const card = view(<CredentialDeliveryCard projectId={7} environmentId={11} />)
  await settle()

  const files = card.getByRole('radio', { name: 'Files only' })
  expect(files.hasAttribute('disabled')).toBe(true)
  const notice = card.getByRole('status')
  expect(notice.textContent).toContain(
    'Files only is not available for this environment'
  )
  expect(notice.textContent).toContain('Docker Compose environment')
  // What it would do is still shown.
  expect(card.container.textContent).toContain(
    'DATABASE_URL_FILE=/run/secrets/DATABASE_URL'
  )
  expect(api.calls.some((call) => call.method === 'PUT')).toBe(false)
  api.restore()
})

test('a failed load offers a retry and no control', async () => {
  const api = mockApi({
    [`GET ${ROUTE}`]: () =>
      jsonResponse(
        {
          title: 'Environment Not Found',
          detail: 'Environment 11 was not found in project 7',
        },
        404
      ),
  })
  const card = view(<CredentialDeliveryCard projectId={7} environmentId={11} />)
  await settle()

  expect(card.container.textContent).toContain(
    'Could not load credential delivery'
  )
  expect(card.container.textContent).toContain(
    'Environment 11 was not found in project 7'
  )
  expect(card.queryByRole('radio')).toBeNull()
  api.restore()
})

test('an environment already on files can go back even where files are unsupported', () => {
  expect(canChangeDelivery(status({ file_supported: true }))).toBe(true)
  expect(canChangeDelivery(status({ file_supported: false }))).toBe(false)
  expect(
    canChangeDelivery(status({ file_supported: false, mode: 'file' }))
  ).toBe(true)
})

test('the copy names the directory the server reports', () => {
  const [env, file] = deliveryChoices('/run/secrets')
  expect(env.value).toBe('env')
  expect(file.value).toBe('file')
  expect(file.description).toContain('/run/secrets')
  expect(fileExample('/run/secrets')).toEqual([
    'DATABASE_URL_FILE=/run/secrets/DATABASE_URL',
    'cat /run/secrets/DATABASE_URL',
  ])
  expect(savedToast('file').title).toBe('Credentials are delivered as files')
  expect(savedToast('env').description).toBe('Applies to the next deployment.')
})

test('a failed refresh keeps an unsaved choice and shows the error beside it', async () => {
  let failing = false
  const api = mockApi({
    [`GET ${ROUTE}`]: () =>
      failing
        ? jsonResponse(
            { title: 'Unavailable', detail: 'The database did not answer' },
            503
          )
        : jsonResponse(status({})),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const card = render(
    <MemoryRouter>
      <QueryClientProvider client={client}>
        <CredentialDeliveryCard projectId={7} environmentId={11} />
      </QueryClientProvider>
    </MemoryRouter>
  )
  await settle()
  fireEvent.click(card.getByRole('radio', { name: 'Files only' }))

  failing = true
  await client.invalidateQueries()
  await settle()
  expect(card.container.textContent).toContain(
    'Could not refresh credential delivery'
  )
  expect(
    card
      .getByRole('radio', { name: 'Files only' })
      .getAttribute('aria-checked'),
    'the unsaved choice survives the failed refresh'
  ).toBe('true')

  failing = false
  fireEvent.click(card.getByRole('button', { name: 'Try again' }))
  await settle()
  expect(card.container.textContent).not.toContain('Could not refresh')
  expect(
    card
      .getByRole('radio', { name: 'Files only' })
      .getAttribute('aria-checked'),
    'and the retry that succeeds'
  ).toBe('true')
  api.restore()
})
