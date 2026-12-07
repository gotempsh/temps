// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { client } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import { installBrowserWindow } from '@/test/dom'
import { IngestLimits, IngestLimitsEditor } from './IngestLimits'

installBrowserWindow()
const originalConfig = client.getConfig()
afterEach(() => {
  cleanup()
  restoreApiClient(originalConfig)
})

const MiB = 1024 * 1024
const limits = {
  spool_max_bytes: 256 * MiB,
  spool_max_inflight_bytes: 32 * MiB,
  spool_min_free_disk_bytes: 512 * MiB,
  batch_events: 200,
  batch_max_age_ms: 500,
  concurrency: 4,
  max_attempts: 5,
}

const json = (body: unknown, code = 200) =>
  new Response(JSON.stringify(body), {
    status: code,
    headers: { 'content-type': 'application/json' },
  })

/** Answers the settings read and records each save's body. */
function serveSettings(holdSave?: Promise<void>) {
  const saved: Array<Record<string, unknown>> = []
  const requested: string[] = []
  client.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL) => {
        const request = input instanceof Request ? input : new Request(input)
        requested.push(`${request.method} ${new URL(request.url).pathname}`)
        if (request.method === 'PUT') {
          saved.push(await request.json())
          await holdSave
          return json({ message: 'saved', revision: 'r2' })
        }
        return json({
          preview_domain: 'apps.example.test',
          revision: 'r1',
          error_ingest: limits,
        })
      },
      { preconnect: fetch.preconnect }
    ),
  })
  return { saved, requested }
}

function withQueries(node: React.ReactNode) {
  return (
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      {node}
    </QueryClientProvider>
  )
}

describe('ingest limits', () => {
  test('saves the edited caps as bytes', async () => {
    const { saved } = serveSettings()
    const view = render(withQueries(<IngestLimitsEditor limits={limits} />))
    expect(view.getByText('Applies after a restart.')).toBeTruthy()
    fireEvent.change(view.getByLabelText('Backlog size (MiB)'), {
      target: { value: '512' },
    })
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(saved.length).toBe(1))
    expect(saved[0]?.error_ingest).toEqual({
      ...limits,
      spool_max_bytes: 512 * MiB,
    })
    expect(saved[0]?.expected_revision).toBe('r1')
  })

  test('fields are locked while a save is in flight', async () => {
    let release = () => {}
    const { saved } = serveSettings(
      new Promise<void>((resolve) => {
        release = resolve
      })
    )
    const view = render(withQueries(<IngestLimitsEditor limits={limits} />))
    const backlog = view.getByLabelText(
      'Backlog size (MiB)'
    ) as HTMLInputElement
    fireEvent.change(backlog, { target: { value: '512' } })
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(saved.length).toBe(1))
    const fields = backlog.closest('fieldset') as HTMLFieldSetElement
    expect(fields.contains(view.getByLabelText('Concurrent writes'))).toBe(true)
    await waitFor(() => expect(fields.disabled).toBe(true))
    release()
    await waitFor(() => expect(fields.disabled).toBe(false))
  })

  test('an out-of-range value is refused next to its field, not sent', async () => {
    const { saved } = serveSettings()
    const view = render(withQueries(<IngestLimitsEditor limits={limits} />))
    fireEvent.change(view.getByLabelText('Concurrent writes'), {
      target: { value: '64' },
    })
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
    expect(await view.findByText('At most 32')).toBeTruthy()
    expect(saved.length).toBe(0)
  })

  test('a role that cannot read settings sees no limits and sends no read', () => {
    const { requested } = serveSettings()
    const view = render(withQueries(<IngestLimits />))
    expect(view.queryByText('Limits')).toBeNull()
    expect(requested).toEqual([])
  })
})
