// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import type { ImageSourceResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EnvironmentImageSourceCard } from './EnvironmentImageSourceCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

const SOURCE = '/projects/3/environments/8/image-source'
const DIGEST = `sha256:${'ab12'.repeat(16)}`
// Far enough away that the card does not poll during a test.
const LATER = new Date(Date.now() + 3_600_000).toISOString()

function source(
  overrides: Partial<ImageSourceResponse> = {}
): ImageSourceResponse {
  return {
    id: 1,
    project_id: 3,
    environment_id: 8,
    image: 'ghcr.io/org/app',
    registry_host: 'ghcr.io',
    repository: 'org/app',
    policy: 'tag',
    tag: 'latest',
    semver_range: null,
    tag_pattern: null,
    interval_seconds: 300,
    paused: false,
    next_scan_at: LATER,
    last_scan_at: null,
    last_scan_status: null,
    last_scan_error: null,
    consecutive_failures: 0,
    last_seen_tag: null,
    last_seen_digest: null,
    last_attempted_tag: null,
    last_attempted_digest: null,
    last_attempted_at: null,
    configured_by: 1,
    created_at: '2026-12-23T10:00:00Z',
    updated_at: '2026-12-23T10:00:00Z',
    ...overrides,
  }
}

const notConfigured = {
  configured: false,
  available: true,
  unavailable_reason: null,
  source: null,
}

function configured(overrides: Partial<ImageSourceResponse> = {}) {
  return {
    configured: true,
    available: true,
    unavailable_reason: null,
    source: source(overrides),
  }
}

function renderCard(
  client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
) {
  return render(
    <QueryClientProvider client={client}>
      <EnvironmentImageSourceCard projectId={3} environmentId={8} />
      <Toaster />
    </QueryClientProvider>
  )
}

async function type(
  view: ReturnType<typeof render>,
  label: string,
  value: string
) {
  await act(async () => {
    fireEvent.change(view.getByLabelText(label), { target: { value } })
  })
}

async function click(view: ReturnType<typeof render>, name: string) {
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name }))
  })
}

test('an environment that follows nothing offers the form, and following an image saves it', async () => {
  let saved: unknown
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(notConfigured),
    [`PUT ${SOURCE}`]: async (request) => {
      saved = await request.json()
      return jsonResponse(source())
    },
  })
  const view = renderCard()

  expect(await view.findByRole('button', { name: 'Follow image' })).toBeTruthy()
  // Nothing to scan, pause or remove yet.
  expect(view.queryByRole('button', { name: 'Scan now' })).toBeNull()
  expect(view.queryByRole('button', { name: 'Stop following' })).toBeNull()
  expect(view.queryByLabelText('Image source state')).toBeNull()

  await type(view, 'Image', 'ghcr.io/org/app')
  await click(view, 'Follow image')

  await waitFor(() => expect(api.called('PUT', SOURCE)).toBe(true))
  expect(saved).toEqual({
    image: 'ghcr.io/org/app',
    policy: 'tag',
    tag: 'latest',
    semver_range: null,
    tag_pattern: null,
    interval_seconds: 300,
    paused: false,
  })
  expect(
    await view.findByText(
      'Following ghcr.io/org/app. The first scan deploys it.'
    )
  ).toBeTruthy()
  // The saved source is shown without asking the server again.
  expect(await view.findByRole('button', { name: 'Scan now' })).toBeTruthy()
  expect(view.getByLabelText('Image source state')).toBeTruthy()
  api.restore()
})

test('an image typed with its tag is refused before anything is sent', async () => {
  const api = mockApi({ [`GET ${SOURCE}`]: () => jsonResponse(notConfigured) })
  const view = renderCard()
  await view.findByRole('button', { name: 'Follow image' })

  await type(view, 'Image', 'ghcr.io/org/app:v1')
  await click(view, 'Follow image')

  expect(
    await view.findByText('Leave the tag out; the policy picks it')
  ).toBeTruthy()
  expect(api.called('PUT', SOURCE)).toBe(false)
  api.restore()
})

test('a version policy asks for a range and sends no tag', async () => {
  let saved: unknown
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(notConfigured),
    [`PUT ${SOURCE}`]: async (request) => {
      saved = await request.json()
      return jsonResponse(
        source({ policy: 'semver', tag: null, semver_range: '>=1.0.0' })
      )
    },
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Follow image' })

  await type(view, 'Image', 'ghcr.io/org/app')
  await act(async () => {
    fireEvent.click(view.getByRole('radio', { name: 'Highest version' }))
  })
  expect(view.queryByLabelText('Tag')).toBeNull()
  await click(view, 'Follow image')
  expect(
    await view.findByText('Enter a version range, or * for any version')
  ).toBeTruthy()
  expect(api.called('PUT', SOURCE)).toBe(false)

  await type(view, 'Version range', '>=1.0.0')
  await click(view, 'Follow image')
  await waitFor(() => expect(api.called('PUT', SOURCE)).toBe(true))
  expect(saved).toMatchObject({
    policy: 'semver',
    tag: null,
    semver_range: '>=1.0.0',
    tag_pattern: null,
  })
  api.restore()
})

test('a refused save shows the reason and keeps what was typed', async () => {
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(notConfigured),
    [`PUT ${SOURCE}`]: () =>
      jsonResponse(
        {
          title: 'Insufficient Permissions',
          status: 403,
          detail: 'This operation requires the deployments:create permission',
        },
        403
      ),
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Follow image' })
  await type(view, 'Image', 'ghcr.io/org/app')
  await click(view, 'Follow image')

  expect(await view.findByText('Could not save the image source')).toBeTruthy()
  expect(
    await view.findByText(
      'This operation requires the deployments:create permission'
    )
  ).toBeTruthy()
  expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe(
    'ghcr.io/org/app'
  )
  expect(view.queryByRole('button', { name: 'Scan now' })).toBeNull()
  api.restore()
})

test('a followed image shows what was found and deployed', async () => {
  const api = mockApi({
    [`GET ${SOURCE}`]: () =>
      jsonResponse(
        configured({
          last_scan_at: '2026-12-23T10:00:00Z',
          last_scan_status: 'ok',
          last_seen_tag: 'latest',
          last_seen_digest: DIGEST,
          last_attempted_tag: 'latest',
          last_attempted_digest: DIGEST,
          last_attempted_at: '2026-12-23T10:00:00Z',
        })
      ),
  })
  const view = renderCard()

  expect(
    await view.findByText(/Found latest \(sha256:ab12ab12ab12\)/)
  ).toBeTruthy()
  expect(view.getByTitle(DIGEST).textContent).toBe('sha256:ab12ab12ab12')
  expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe(
    'ghcr.io/org/app'
  )
  // Nothing was changed, so there is nothing to save.
  expect(
    (view.getByRole('button', { name: 'Save' }) as HTMLButtonElement).disabled
  ).toBe(true)
  api.restore()
})

test('a failed scan shows the registry error', async () => {
  const api = mockApi({
    [`GET ${SOURCE}`]: () =>
      jsonResponse(
        configured({
          last_scan_at: '2026-12-23T10:00:00Z',
          last_scan_status: 'failed',
          last_scan_error: 'The registry refused the credentials for ghcr.io',
          consecutive_failures: 3,
        })
      ),
  })
  const view = renderCard()

  expect(
    await view.findByText(
      /The registry refused the credentials for ghcr\.io \(3 scans in a row\)/
    )
  ).toBeTruthy()
  expect(view.getByText('Nothing yet')).toBeTruthy()
  api.restore()
})

test('scan now and deploy again ask the server for different things', async () => {
  const bodies: unknown[] = []
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(configured()),
    [`POST ${SOURCE}/sync`]: async (request) => {
      bodies.push(await request.json())
      return jsonResponse(source(), 202)
    },
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Scan now' })

  await click(view, 'Scan now')
  expect(
    await view.findByText('Scan requested. A new image is deployed when found.')
  ).toBeTruthy()
  await click(view, 'Deploy again')
  expect(
    await view.findByText(
      "Scan requested. The registry's image is deployed unless it is already running."
    )
  ).toBeTruthy()

  expect(bodies).toEqual([{ redeploy: false }, { redeploy: true }])
  api.restore()
})

test('a paused source cannot be scanned until it is resumed', async () => {
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(configured({ paused: true })),
  })
  const view = renderCard()

  const scan = (await view.findByRole('button', {
    name: 'Scan now',
  })) as HTMLButtonElement
  expect(scan.disabled).toBe(true)
  expect(
    (view.getByRole('button', { name: 'Deploy again' }) as HTMLButtonElement)
      .disabled
  ).toBe(true)
  expect(view.getByText('Paused', { selector: 'span' })).toBeTruthy()
  expect(
    view.getByRole('switch', { name: 'Paused' }).getAttribute('aria-checked')
  ).toBe('true')
  api.restore()
})

test('stop following names the image, and removes the source only when confirmed', async () => {
  let removed = false
  const api = mockApi({
    [`GET ${SOURCE}`]: () =>
      jsonResponse(removed ? notConfigured : configured()),
    [`DELETE ${SOURCE}`]: () => {
      removed = true
      return new Response(null, { status: 204 })
    },
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Stop following' })

  await click(view, 'Stop following')
  expect(
    await view.findByText('Stop following image ghcr.io/org/app?')
  ).toBeTruthy()
  expect(api.called('DELETE', SOURCE)).toBe(false)

  // The dialog's button comes after the section's.
  const buttons = view.getAllByRole('button', { name: 'Stop following' })
  const confirm = buttons[buttons.length - 1]
  await act(async () => {
    fireEvent.click(confirm)
  })

  await waitFor(() => expect(api.called('DELETE', SOURCE)).toBe(true))
  expect(
    await view.findByText('The environment no longer follows an image')
  ).toBeTruthy()
  // Back to the state it can be followed from.
  expect(await view.findByRole('button', { name: 'Follow image' })).toBeTruthy()
  api.restore()
})

test('a read that started before the source was removed does not bring it back', async () => {
  let reads = 0
  let removed = false
  let answerStaleRead: () => void = () => {}
  const api = mockApi({
    [`GET ${SOURCE}`]: async () => {
      reads += 1
      if (reads === 2) {
        // Sent while the source still existed, answered after it was removed.
        await new Promise<void>((resolve) => {
          answerStaleRead = resolve
        })
        return jsonResponse(configured())
      }
      return jsonResponse(removed ? notConfigured : configured())
    },
    [`DELETE ${SOURCE}`]: () => {
      removed = true
      return new Response(null, { status: 204 })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = renderCard(client)
  await view.findByRole('button', { name: 'Stop following' })

  void client.refetchQueries()
  await waitFor(() => expect(reads).toBe(2))

  await click(view, 'Stop following')
  await view.findByText('Stop following image ghcr.io/org/app?')
  const buttons = view.getAllByRole('button', { name: 'Stop following' })
  await act(async () => {
    fireEvent.click(buttons[buttons.length - 1])
  })
  expect(await view.findByRole('button', { name: 'Follow image' })).toBeTruthy()

  await act(async () => {
    answerStaleRead()
    await new Promise((resolve) => setTimeout(resolve, 20))
  })

  expect(view.getByRole('button', { name: 'Follow image' })).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Scan now' })).toBeNull()
  api.restore()
})

test('a removal asks again whether an image can be followed here', async () => {
  // The project stopped deploying images while the page was open: the read
  // the card holds still says an image can be followed.
  let removed = false
  const api = mockApi({
    [`GET ${SOURCE}`]: () =>
      jsonResponse(
        removed
          ? {
              configured: false,
              available: false,
              unavailable_reason:
                'Project 3 cannot follow an image: it runs outside Temps',
              source: null,
            }
          : configured()
      ),
    [`DELETE ${SOURCE}`]: () => {
      removed = true
      return new Response(null, { status: 204 })
    },
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Stop following' })

  await click(view, 'Stop following')
  await view.findByText('Stop following image ghcr.io/org/app?')
  const buttons = view.getAllByRole('button', { name: 'Stop following' })
  await act(async () => {
    fireEvent.click(buttons[buttons.length - 1])
  })

  await waitFor(() => expect(api.called('DELETE', SOURCE)).toBe(true))
  await waitFor(() => expect(view.queryByText('Image source')).toBeNull())
  expect(view.queryByRole('button', { name: 'Follow image' })).toBeNull()
  api.restore()
})

test('nothing is shown where an image cannot be followed', async () => {
  const api = mockApi({
    [`GET ${SOURCE}`]: () =>
      jsonResponse({
        configured: false,
        available: false,
        unavailable_reason:
          'Environment 8 of project 3 is a preview environment',
        source: null,
      }),
  })
  const view = renderCard()

  await waitFor(() => expect(api.called('GET', SOURCE)).toBe(true))
  await waitFor(() => expect(view.queryByText('Image source')).toBeNull())
  expect(view.queryByRole('button', { name: 'Follow image' })).toBeNull()
  api.restore()
})

test('a source that can no longer deploy says why and can still be removed', async () => {
  const api = mockApi({
    [`GET ${SOURCE}`]: () =>
      jsonResponse({
        ...configured(),
        available: false,
        unavailable_reason:
          'Project 3 cannot follow an image: it runs outside Temps',
      }),
  })
  const view = renderCard()

  expect(
    await view.findByText('This environment cannot follow an image')
  ).toBeTruthy()
  expect(
    view.getByText('Project 3 cannot follow an image: it runs outside Temps')
  ).toBeTruthy()
  expect(
    (view.getByRole('button', { name: 'Scan now' }) as HTMLButtonElement)
      .disabled
  ).toBe(true)
  expect(
    (view.getByRole('button', { name: 'Stop following' }) as HTMLButtonElement)
      .disabled
  ).toBe(false)
  api.restore()
})

test('a failed load offers a retry instead of an empty form', async () => {
  let attempts = 0
  const api = mockApi({
    [`GET ${SOURCE}`]: () => {
      attempts += 1
      return attempts === 1
        ? jsonResponse({ title: 'Internal Server Error', status: 500 }, 500)
        : jsonResponse(notConfigured)
    },
  })
  const view = renderCard()

  expect(await view.findByText('Could not load the image source')).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Follow image' })).toBeNull()

  await click(view, 'Try again')
  expect(await view.findByRole('button', { name: 'Follow image' })).toBeTruthy()
  api.restore()
})
