// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import type { ExternalServiceInfo } from '@/api/client/types.gen'
import { createAppQueryClient } from '@/test/app-query-client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EditServiceDialog } from './EditServiceDialog'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

function service(id: number, name: string): ExternalServiceInfo {
  return {
    id,
    name,
    service_type: 'postgres',
    status: 'running',
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  } as ExternalServiceInfo
}

// CodeRabbit on #2267: unsaved edits survive a refetch, so the dialog,
// reused for another service (browser Back to another service page), kept
// the first service's edit and would have saved it to the second one.
test('an unsaved edit never carries over to another service', async () => {
  mockApi({
    'GET /external-services/types/postgres/parameters': () =>
      jsonResponse([
        { name: 'max_connections', type: 'string', required: false },
      ]),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const dialog = (target: ExternalServiceInfo, maxConnections: string) => (
    <QueryClientProvider client={client}>
      <EditServiceDialog
        open
        onOpenChange={() => {}}
        service={target}
        currentParameters={{ max_connections: maxConnections }}
        onSuccess={() => {}}
      />
    </QueryClientProvider>
  )

  const { rerender } = render(dialog(service(1, 'orders-db'), '100'))
  const first = await screen.findByLabelText('max_connections')
  await waitFor(() => expect((first as HTMLInputElement).value).toBe('100'))
  fireEvent.change(first, { target: { value: '250' } })
  expect((first as HTMLInputElement).value).toBe('250')

  rerender(dialog(service(2, 'billing-db'), '300'))
  await waitFor(() =>
    expect(
      (screen.getByLabelText('max_connections') as HTMLInputElement).value
    ).toBe('300')
  )
})

// A port the server saved but could not bind (409 "Host Port Not Applied")
// is the stored value: typing the previous port back must send it, or the
// server would retry the port the user just reverted.
test('a port saved but not applied can be set back from the open dialog', async () => {
  const sent: Array<Record<string, unknown>> = []
  let attempt = 0
  mockApi({
    'GET /external-services/types/redis/parameters': () =>
      jsonResponse([{ name: 'port', type: 'string', required: false }]),
    'PUT /external-services/7': async (request) => {
      const body = (await request.json()) as {
        parameters: Record<string, unknown>
      }
      sent.push(body.parameters)
      attempt += 1
      return attempt === 1
        ? jsonResponse(
            {
              type: 'about:blank',
              title: 'Host Port Not Applied',
              status: 409,
              detail: 'The edited host port of service cache was not applied',
            },
            409
          )
        : jsonResponse({ ...service(7, 'cache'), service_type: 'redis' })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  let refetched = 0
  render(
    <QueryClientProvider client={client}>
      <EditServiceDialog
        open
        onOpenChange={() => {}}
        service={{ ...service(7, 'cache'), service_type: 'redis' }}
        currentParameters={{ port: '6379' }}
        onSuccess={() => {}}
        onSavedNotApplied={() => {
          refetched += 1
        }}
      />
    </QueryClientProvider>
  )

  const port = (await screen.findByLabelText('port')) as HTMLInputElement
  await waitFor(() => expect(port.value).toBe('6379'))
  fireEvent.change(port, { target: { value: '6390' } })
  fireEvent.click(await screen.findByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toEqual({ port: '6390' })
  await waitFor(() => expect(refetched).toBe(1))

  fireEvent.change(port, { target: { value: '6379' } })
  await waitFor(() =>
    expect(
      (screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
  )
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({ port: '6379' })
})

function redisDialog(
  client: QueryClient,
  port: string,
  onSavedNotApplied: () => void = () => {}
) {
  return (
    <QueryClientProvider client={client}>
      <EditServiceDialog
        open
        onOpenChange={() => {}}
        service={{ ...service(7, 'cache'), service_type: 'redis' }}
        currentParameters={{ port }}
        onSuccess={() => {}}
        onSavedNotApplied={onSavedNotApplied}
      />
      <Toaster />
    </QueryClientProvider>
  )
}

const PORT_NOT_APPLIED = {
  type: 'about:blank',
  title: 'Host Port Not Applied',
  status: 409,
  detail:
    'The edited host port of service cache was not applied (host port for 6379/tcp is 6379, not 6390)',
}

// Review of #2555: handling the 409 replaced the app's failure toast, so a
// failed save left the dialog open with nothing said, including a port that
// was saved while the container kept the old one.
test('a failed save says why, whether or not it was stored', async () => {
  for (const [status, body] of [
    [409, PORT_NOT_APPLIED],
    [500, { title: 'Internal Server Error', detail: 'docker is unreachable' }],
  ] as const) {
    mockApi({
      'GET /external-services/types/redis/parameters': () =>
        jsonResponse([{ name: 'port', type: 'string', required: false }]),
      'PUT /external-services/7': () => jsonResponse(body, status),
    })
    render(redisDialog(createAppQueryClient(), '6379'))
    const port = (await screen.findByLabelText('port')) as HTMLInputElement
    await waitFor(() => expect(port.value).toBe('6379'))
    fireEvent.change(port, { target: { value: '6390' } })
    await act(async () => {
      fireEvent.click(await screen.findByRole('button', { name: 'Save' }))
    })
    expect(await screen.findByText('Failed to update service')).toBeTruthy()
    expect(await screen.findByText(body.detail)).toBeTruthy()
    cleanup()
    toast.dismiss()
  }
})

// Review of #2555: the 409 marked the live form as saved, so a port typed
// while the save was pending was taken for the stored one: the refetch
// overwrote it, or the next save left it out as unchanged.
test('an edit made while a save was pending is kept after a 409', async () => {
  const sent: Array<Record<string, unknown>> = []
  let answerFirst: (response: Response) => void = () => {}
  mockApi({
    'GET /external-services/types/redis/parameters': () =>
      jsonResponse([{ name: 'port', type: 'string', required: false }]),
    'PUT /external-services/7': async (request) => {
      const body = (await request.json()) as {
        parameters: Record<string, unknown>
      }
      sent.push(body.parameters)
      if (sent.length === 1) {
        return new Promise<Response>((resolve) => {
          answerFirst = resolve
        })
      }
      return jsonResponse({ ...service(7, 'cache'), service_type: 'redis' })
    },
  })
  const client = createAppQueryClient()
  const view = render(redisDialog(client, '6379'))
  const port = (await screen.findByLabelText('port')) as HTMLInputElement
  await waitFor(() => expect(port.value).toBe('6379'))
  fireEvent.change(port, { target: { value: '6390' } })
  fireEvent.click(await screen.findByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toEqual({ port: '6390' })

  // Typed while the server is still trying the replacement.
  fireEvent.change(port, { target: { value: '6391' } })
  await act(async () => {
    answerFirst(jsonResponse(PORT_NOT_APPLIED, 409))
  })
  expect(await screen.findByText('Failed to update service')).toBeTruthy()

  // The page refetches: the stored port is now the one first saved.
  view.rerender(redisDialog(client, '6390'))
  await waitFor(() => expect(port.value).toBe('6391'))

  await waitFor(() =>
    expect(
      (screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
  )
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({ port: '6391' })
})

// Review of #2555: a port the server rolled back (the replacement failed and
// the previous port is stored again) was taken for a saved edit, so a retry
// before the refetch landed sent nothing, and after it the refetch reset the
// field to the old port. The port asked for stays an unsaved edit.
test('a rolled-back port is sent again on retry, before and after the refetch', async () => {
  const sent: Array<Record<string, unknown>> = []
  mockApi({
    'GET /external-services/types/redis/parameters': () =>
      jsonResponse([{ name: 'port', type: 'string', required: false }]),
    'PUT /external-services/7': async (request) => {
      const body = (await request.json()) as {
        parameters: Record<string, unknown>
      }
      sent.push(body.parameters)
      return sent.length === 1
        ? jsonResponse(
            {
              type: 'about:blank',
              title: 'Port Change Rolled Back',
              status: 409,
              detail: 'The edited host port of service cache was rolled back',
              restored_ports: { port: '6379' },
            },
            409
          )
        : jsonResponse({ ...service(7, 'cache'), service_type: 'redis' })
    },
  })
  const client = createAppQueryClient()
  let refetched = 0
  const view = render(
    redisDialog(client, '6379', () => {
      refetched += 1
    })
  )
  const port = (await screen.findByLabelText('port')) as HTMLInputElement
  await waitFor(() => expect(port.value).toBe('6379'))
  fireEvent.change(port, { target: { value: '6390' } })
  fireEvent.click(await screen.findByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toEqual({ port: '6390' })
  expect(await screen.findByText('Failed to update service')).toBeTruthy()
  await waitFor(() => expect(refetched).toBe(1))

  // Retried while the refetch is still pending: the port is still the edit.
  expect(port.value).toBe('6390')
  await waitFor(() =>
    expect(
      (screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
  )
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({ port: '6390' })

  // The refetch brings the restored port; the edit is not overwritten.
  view.rerender(redisDialog(client, '6379'))
  await waitFor(() => expect(port.value).toBe('6390'))
})

// Review of #2555: a port and image edit that was rolled back stored both as
// they were, but the form took the image it sent for the stored one, so a
// retry after fixing the port sent only the port and the old image stayed.
// The image named in the 409 is the baseline: the retry sends it again.
test('a retry after a rolled-back port and image edit still sends the image', async () => {
  const sent: Array<Record<string, unknown>> = []
  mockApi({
    'GET /external-services/types/mariadb/parameters': () =>
      jsonResponse([
        { name: 'port', type: 'string', required: false },
        { name: 'docker_image', type: 'string', required: false },
      ]),
    'PUT /external-services/9': async (request) => {
      const body = (await request.json()) as {
        parameters: Record<string, unknown>
      }
      sent.push(body.parameters)
      return sent.length === 1
        ? jsonResponse(
            {
              type: 'about:blank',
              title: 'Port Change Rolled Back',
              status: 409,
              detail: 'The edited host port of service orders was rolled back',
              restored_ports: { port: '3306' },
              restored_parameters: {
                port: '3306',
                docker_image: 'mariadb:11.4',
              },
            },
            409
          )
        : jsonResponse({ ...service(9, 'orders'), service_type: 'mariadb' })
    },
  })
  const client = createAppQueryClient()
  render(
    <QueryClientProvider client={client}>
      <EditServiceDialog
        open
        onOpenChange={() => {}}
        service={{ ...service(9, 'orders'), service_type: 'mariadb' }}
        currentParameters={{ port: '3306', docker_image: 'mariadb:11.4' }}
        onSuccess={() => {}}
        onSavedNotApplied={() => {}}
      />
      <Toaster />
    </QueryClientProvider>
  )
  const port = (await screen.findByLabelText('port')) as HTMLInputElement
  const image = (await screen.findByLabelText(
    'docker_image'
  )) as HTMLInputElement
  await waitFor(() => expect(image.value).toBe('mariadb:11.4'))
  fireEvent.change(port, { target: { value: '3399' } })
  fireEvent.change(image, { target: { value: 'mariadb:11.8' } })
  fireEvent.click(await screen.findByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toEqual({ port: '3399', docker_image: 'mariadb:11.8' })
  expect(await screen.findByText('Failed to update service')).toBeTruthy()

  // The user fixes the port and saves again.
  fireEvent.change(port, { target: { value: '3400' } })
  await waitFor(() =>
    expect(
      (screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
  )
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({ port: '3400', docker_image: 'mariadb:11.8' })
})
