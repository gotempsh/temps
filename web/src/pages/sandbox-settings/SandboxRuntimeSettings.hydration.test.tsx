// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { Toaster, toast } from 'sonner'
import { MemoryRouter } from 'react-router'

import { getSandboxResourceDefaultsOptions } from '@/api/client/@tanstack/react-query.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { SandboxRuntimeSettings } from './SandboxRuntimeSettings'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

/**
 * Settings are often already cached when this page mounts (another settings
 * page read them). The form must be filled from that cached value, or the
 * next save sends the empty defaults back and overwrites the stored ones.
 */
test('settings already in the cache fill the form on the first render', () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(['platform-settings'], {
    agent_sandbox: { sandbox_backend: 'firecracker' },
    ai_config: {
      config_repo: 'acme/global-config',
      config_repo_branch: 'release',
      config_repo_allowlist: ['acme/shared-config', 'platform/*'],
    },
  })
  client.setQueryData(
    getSandboxResourceDefaultsOptions({ query: { backend: 'firecracker' } })
      .queryKey,
    {
      cpu: 0.1,
      max_cpu: 0.1,
      host_cpu_cores: 2,
      memory_mb: 256,
      max_memory_mb: 256,
      host_memory_mb: 2048,
      pids: 256,
      max_pids: 4096,
      timeout_secs: 3600,
      agent_cpu: 2,
      agent_memory_mb: 1024,
      max_timeout_secs: 86400,
    }
  )
  const html = renderToStaticMarkup(settingsTree(client))

  expect(html).toContain('acme/shared-config')
  expect(html).toContain('platform/*')
  expect(html).toContain('Default: 2 cores (host has 2) · Max: 2 cores')
  expect(html).toContain('Default: 1024 MB (host has 2048) · Max: 2048 MB')
  expect(html).toContain('acme/global-config')
  // Retention also waits for an idle deadline still ahead of a pause.
  expect(html).toContain('paused before its')
  expect(html).toContain('idle deadline also waits')
})

function settingsTree(client: QueryClient) {
  const auth = {
    user: { id: 1, role: 'admin' },
    isLoading: false,
    error: null,
    logout: async () => {},
    refetch: () => {},
  } as unknown as React.ContextType<typeof AuthContext>

  return (
    <QueryClientProvider client={client}>
      <AuthContext.Provider value={auth}>
        <MemoryRouter>
          <SandboxRuntimeSettings />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('retrying a failed placement lookup preserves edits and refreshes the limits', async () => {
  let attempts = 0
  const api = mockApi({
    'GET /v1/sandboxes/resource-defaults': () => {
      attempts += 1
      return attempts === 1
        ? jsonResponse(
            {
              title: 'Placement unavailable',
              status: 503,
              detail: 'Docker capacity is unavailable.',
            },
            503
          )
        : jsonResponse({
            host_cpu_cores: 2,
            host_memory_mb: 2048,
            agent_cpu: 1,
            agent_memory_mb: 1024,
          })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(['platform-settings'], {
    agent_sandbox: {
      sandbox_backend: 'docker',
      cpu_limit: 1,
      memory_limit_mb: 1024,
    },
  })
  client.setQueryData(['sandbox-status'], null)
  try {
    const view = render(settingsTree(client))
    const placementError = await view.findByText(
      'Sandbox placement limits unavailable'
    )
    const alert = placementError.closest('[role="alert"]')
    if (!(alert instanceof HTMLElement))
      throw new Error('Missing placement alert')
    expect(view.getByText(/Docker capacity is unavailable/)).toBeTruthy()
    const field = view.getByLabelText('Memory (MB)') as HTMLInputElement
    fireEvent.change(field, { target: { value: '1536' } })
    fireEvent.click(within(alert).getByRole('button', { name: 'Retry' }))
    await waitFor(() =>
      expect(
        view.queryByText('Sandbox placement limits unavailable')
      ).toBeNull()
    )
    expect(view.getByText(/Default: 1 cores/)).toBeTruthy()
    expect(attempts).toBe(2)
    expect(field.value).toBe('1536')
  } finally {
    api.restore()
  }
})

test('a settings refetch keeps an unsaved edit instead of resetting it', async () => {
  const api = mockApi({
    'GET /v1/sandboxes/resource-defaults': () =>
      jsonResponse({
        host_cpu_cores: 2,
        host_memory_mb: 2048,
        agent_cpu: 1,
        agent_memory_mb: 1024,
      }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  const stored = {
    sandbox_backend: 'docker',
    cpu_limit: 1,
    memory_limit_mb: 1024,
    stopped_sandbox_retention_days: 7,
  }
  client.setQueryData(['platform-settings'], { agent_sandbox: stored })
  client.setQueryData(['sandbox-status'], null)
  try {
    const view = render(settingsTree(client))
    const field = view.getByLabelText(
      'Destroy stopped sandboxes after (days)'
    ) as HTMLInputElement
    const pids = view.getByLabelText(
      'Max processes per sandbox'
    ) as HTMLInputElement
    expect(field.value).toBe('7')

    // Settings saved elsewhere replace the cached document (the query
    // notifies its observers on a timer, hence the wait).
    const refetch = async (agent_sandbox: Record<string, unknown>) => {
      await act(async () => {
        client.setQueryData(['platform-settings'], { agent_sandbox })
        await new Promise((resolve) => setTimeout(resolve, 20))
      })
    }

    // With nothing edited, the form takes the new stored values.
    await refetch({ ...stored, max_pids_limit: 512 })
    expect(pids.value).toBe('512')

    // An unsaved edit survives the next one instead of being reset to 7.
    fireEvent.change(field, { target: { value: '0' } })
    await refetch({ ...stored, max_pids_limit: 1024 })
    expect(field.value).toBe('0')
  } finally {
    api.restore()
  }
})

test('a save of edits made before a refetch names the revision they started from', async () => {
  let sent: { expected_revision?: string | null } | undefined
  const stored = {
    sandbox_backend: 'docker',
    cpu_limit: 1,
    memory_limit_mb: 1024,
    stopped_sandbox_retention_days: 7,
  }
  const api = mockApi({
    'GET /v1/sandboxes/resource-defaults': () =>
      jsonResponse({
        host_cpu_cores: 2,
        host_memory_mb: 2048,
        agent_cpu: 1,
        agent_memory_mb: 1024,
      }),
    'GET /settings': () =>
      jsonResponse({
        preview_domain: 'example.com',
        agent_sandbox: { ...stored, max_pids_limit: 1024 },
        revision: 'r2',
      }),
    'PUT /settings': async (request) => {
      sent = await request.json()
      return jsonResponse({ message: 'Updated', revision: 'r3' })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(['platform-settings'], {
    agent_sandbox: stored,
    revision: 'r1',
  })
  client.setQueryData(['sandbox-status'], null)
  try {
    const view = render(settingsTree(client))
    const field = view.getByLabelText(
      'Destroy stopped sandboxes after (days)'
    ) as HTMLInputElement
    fireEvent.change(field, { target: { value: '0' } })

    // Another admin saves while the edit is unsaved; the form keeps the
    // edit and does not show their value.
    await act(async () => {
      client.setQueryData(['platform-settings'], {
        agent_sandbox: { ...stored, max_pids_limit: 1024 },
        revision: 'r2',
      })
      await new Promise((resolve) => setTimeout(resolve, 20))
    })
    expect(field.value).toBe('0')

    // The save is based on r1, so the server refuses it rather than let
    // this page's older max-processes value revert theirs.
    fireEvent.click(view.getByRole('button', { name: /save/i }))
    await waitFor(() => expect(sent).toBeDefined())
    expect(sent?.expected_revision).toBe('r1')
  } finally {
    api.restore()
  }
})

test('an edit made while a save is in flight stays as the unsaved draft', async () => {
  const sent: { expected_revision?: string | null }[] = []
  let finishSave: (() => void) | undefined
  const stored = {
    sandbox_backend: 'docker',
    cpu_limit: 1,
    memory_limit_mb: 1024,
    stopped_sandbox_retention_days: 7,
  }
  const api = mockApi({
    'GET /v1/sandboxes/resource-defaults': () =>
      jsonResponse({
        host_cpu_cores: 2,
        host_memory_mb: 2048,
        agent_cpu: 1,
        agent_memory_mb: 1024,
      }),
    'GET /settings': () =>
      jsonResponse({
        preview_domain: 'example.com',
        agent_sandbox: stored,
        revision: sent.length === 0 ? 'r1' : 'r2',
      }),
    'PUT /settings': async (request) => {
      sent.push(await request.json())
      if (sent.length === 1) {
        // Hold the first save until the test has edited the form.
        await new Promise<void>((resolve) => {
          finishSave = resolve
        })
        return jsonResponse({ message: 'Updated', revision: 'r2' })
      }
      return jsonResponse({ message: 'Updated', revision: 'r3' })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(['platform-settings'], {
    agent_sandbox: stored,
    revision: 'r1',
  })
  client.setQueryData(['sandbox-status'], null)
  try {
    const view = render(settingsTree(client))
    const retention = view.getByLabelText(
      'Destroy stopped sandboxes after (days)'
    ) as HTMLInputElement
    const pids = view.getByLabelText(
      'Max processes per sandbox'
    ) as HTMLInputElement
    fireEvent.change(retention, { target: { value: '3' } })
    fireEvent.click(view.getByRole('button', { name: /save/i }))
    await waitFor(() => expect(finishSave).toBeDefined())

    // Edited while the first save is in flight.
    fireEvent.change(pids, { target: { value: '900' } })
    await act(async () => {
      finishSave?.()
      await new Promise((resolve) => setTimeout(resolve, 50))
    })

    // The edit survives the save's reload and is still unsaved; saving it
    // is based on the revision the first save produced, not refused.
    expect(pids.value).toBe('900')
    fireEvent.click(view.getByRole('button', { name: /save/i }))
    await waitFor(() => expect(sent).toHaveLength(2))
    expect(sent[0].expected_revision).toBe('r1')
    expect(sent[1].expected_revision).toBe('r2')
  } finally {
    api.restore()
  }
})

test('an edit typed while "Load latest" is reading stays as the draft', async () => {
  const sent: { expected_revision?: string | null }[] = []
  let releaseRead: (() => void) | undefined
  let holdReads = false
  const stored = {
    sandbox_backend: 'docker',
    cpu_limit: 1,
    memory_limit_mb: 1024,
    stopped_sandbox_retention_days: 7,
  }
  // Another admin has turned retention off since this page loaded.
  const latest = {
    preview_domain: 'example.com',
    agent_sandbox: { ...stored, stopped_sandbox_retention_days: 0 },
    revision: 'r2',
  }
  const api = mockApi({
    'GET /v1/sandboxes/resource-defaults': () =>
      jsonResponse({
        host_cpu_cores: 2,
        host_memory_mb: 2048,
        agent_cpu: 1,
        agent_memory_mb: 1024,
      }),
    'GET /settings': async () => {
      if (holdReads) {
        await new Promise<void>((resolve) => {
          releaseRead = resolve
        })
      }
      return jsonResponse(latest)
    },
    'PUT /settings': async (request) => {
      sent.push(await request.json())
      return jsonResponse(
        {
          title: 'Settings Changed Since They Were Read',
          detail: 'Platform settings changed since it was read',
          expected_revision: 'r1',
          current_revision: 'r2',
        },
        409
      )
    },
  })
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, staleTime: Infinity },
      mutations: { retry: false },
    },
  })
  client.setQueryData(['platform-settings'], {
    agent_sandbox: stored,
    revision: 'r1',
  })
  client.setQueryData(['sandbox-status'], null)
  try {
    const view = render(
      <>
        {settingsTree(client)}
        <Toaster />
      </>
    )
    const retention = view.getByLabelText(
      'Destroy stopped sandboxes after (days)'
    ) as HTMLInputElement
    const pids = view.getByLabelText(
      'Max processes per sandbox'
    ) as HTMLInputElement
    fireEvent.change(retention, { target: { value: '3' } })
    fireEvent.click(view.getByRole('button', { name: /^save$/i }))
    await waitFor(() => expect(sent).toHaveLength(1))

    // "Load latest", and an edit typed while its read is out.
    holdReads = true
    fireEvent.click(await screen.findByRole('button', { name: 'Load latest' }))
    await waitFor(() => expect(releaseRead).toBeDefined())
    fireEvent.change(pids, { target: { value: '900' } })
    holdReads = false
    await act(async () => {
      releaseRead?.()
      await new Promise((resolve) => setTimeout(resolve, 50))
    })

    // The draft survives the read, and saving it is still based on r1, so
    // it is refused again instead of turning the cleanup back on.
    expect(retention.value).toBe('3')
    expect(pids.value).toBe('900')
    fireEvent.click(view.getByRole('button', { name: /^save$/i }))
    await waitFor(() => expect(sent).toHaveLength(2))
    expect(sent[1].expected_revision).toBe('r1')

    // A "Load latest" with no edit during its read takes their values.
    toast.dismiss()
    const loadLatest = await screen.findByRole('button', {
      name: 'Load latest',
    })
    await act(async () => {
      fireEvent.click(loadLatest)
      await new Promise((resolve) => setTimeout(resolve, 50))
    })
    await waitFor(() => expect(retention.value).toBe('0'))
    expect(pids.value).toBe('')
  } finally {
    api.restore()
  }
})

test('a failed refresh keeps the last known sandbox status and says so', async () => {
  let answer = () => jsonResponse({ detail: 'proxy restarting' }, 503)
  const api = mockApi({
    'GET /v1/sandboxes/resource-defaults': () =>
      jsonResponse({
        host_cpu_cores: 2,
        host_memory_mb: 2048,
        agent_cpu: 1,
        agent_memory_mb: 1024,
      }),
    'GET /settings/sandbox-status': () => answer(),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(['platform-settings'], {
    agent_sandbox: { sandbox_backend: 'docker' },
  })
  const status = {
    docker_available: true,
    image_ready: true,
    image_name: 'sandbox:latest',
    firecracker_available: false,
  }
  client.setQueryData(['sandbox-status'], status)
  try {
    const view = render(settingsTree(client))
    const refresh = view.getByRole('button', { name: 'Refresh Docker status' })
    fireEvent.click(refresh)
    await view.findByText('Docker status unavailable')
    expect(view.getByText('Docker: connected')).toBeTruthy()
    expect(client.getQueryData<typeof status>(['sandbox-status'])).toEqual(
      status
    )

    answer = () => jsonResponse(status)
    fireEvent.click(refresh)
    await waitFor(() =>
      expect(view.queryByText('Docker status unavailable')).toBeNull()
    )
  } finally {
    api.restore()
  }
})
