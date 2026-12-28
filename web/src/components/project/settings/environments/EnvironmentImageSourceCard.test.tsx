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
    version: '1.0',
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
  // A first save names "nothing is followed": it is refused, not applied
  // over it, when somebody else created a source since the form was loaded.
  expect(saved).toEqual({
    version: 'none',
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

test('a rollback pause says why, and Resume sends only that', async () => {
  let saved: unknown
  const paused = {
    paused: true,
    pause_reason: 'rollback',
    last_attempted_tag: 'latest',
    last_attempted_digest: DIGEST,
    last_deployment: {
      deployment_id: 41,
      state: 'failed',
      tag: 'latest',
      digest: DIGEST,
    },
    last_deployed: {
      deployment_id: 40,
      state: 'completed',
      tag: 'v1',
      digest: DIGEST,
    },
    last_failed: {
      deployment_id: 41,
      state: 'failed',
      tag: 'latest',
      digest: DIGEST,
    },
  }
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(configured(paused)),
    [`PUT ${SOURCE}`]: async (request) => {
      saved = await request.json()
      return jsonResponse(source({ version: '1.1' }))
    },
  })
  const view = renderCard()

  expect(await view.findByText('Paused after a rollback')).toBeTruthy()
  expect(view.getByText(/Resuming does not undo the rollback/)).toBeTruthy()
  expect(view.getByText(/#41 failed/)).toBeTruthy()
  expect(view.getByText('#40 v1 sha256:ab12ab12ab12')).toBeTruthy()
  expect(view.getByText('#41 latest sha256:ab12ab12ab12')).toBeTruthy()

  // An edit that is not saved would be lost with the answer to a resume.
  await type(view, 'Image', 'ghcr.io/org/other')
  expect(button(view, 'Resume').disabled).toBe(true)
  await click(view, 'Discard')

  await click(view, 'Resume')
  await waitFor(() => expect(view.queryByText(/after a rollback/)).toBeNull())
  expect(saved).toMatchObject({
    version: '1.0',
    image: 'ghcr.io/org/app',
    tag: 'latest',
    paused: false,
  })
  api.restore()
})

test('a source a person paused shows no rollback', async () => {
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(configured({ paused: true })),
  })
  const view = renderCard()

  expect(await view.findByRole('button', { name: 'Scan now' })).toBeTruthy()
  expect(view.queryByText('Paused after a rollback')).toBeNull()
  expect(view.queryByRole('button', { name: 'Resume' })).toBeNull()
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
      "Scan requested. The registry's image is deployed unless it is already running and nothing else is being deployed."
    )
  ).toBeTruthy()

  // Each names the saved source it was asked for.
  expect(bodies).toEqual([
    { version: '1.0', redeploy: false },
    { version: '1.0', redeploy: true },
  ])
  api.restore()
})

const CHANGED = {
  title: 'Image Source Changed',
  status: 409,
  detail:
    'The image source of environment 8 in project 3 is not the one this request was made for',
}

function button(view: ReturnType<typeof render>, name: string) {
  return view.getByRole('button', { name }) as HTMLButtonElement
}

test('scan now and deploy again wait for unsaved edits, and say which image they read', async () => {
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(configured()),
    [`POST ${SOURCE}/sync`]: () => jsonResponse(source(), 202),
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Scan now' })
  expect(button(view, 'Scan now').disabled).toBe(false)
  expect(button(view, 'Scan now').title).toContain('ghcr.io/org/app:latest')
  expect(button(view, 'Deploy again').title).toContain('ghcr.io/org/app:latest')

  // Another image is typed and not saved: a scan would still read the saved one.
  await type(view, 'Image', 'ghcr.io/org/other')

  expect(button(view, 'Scan now').disabled).toBe(true)
  expect(button(view, 'Deploy again').disabled).toBe(true)
  const reason = view.getByText(
    /read the saved image, ghcr\.io\/org\/app:latest/
  )
  expect(reason.textContent).toContain('Save or discard your changes')
  expect(button(view, 'Scan now').getAttribute('aria-describedby')).toBe(
    reason.id
  )
  expect(api.called('POST', `${SOURCE}/sync`)).toBe(false)

  await click(view, 'Discard')
  expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe(
    'ghcr.io/org/app'
  )
  expect(button(view, 'Scan now').disabled).toBe(false)
  expect(view.queryByText(/read the saved image/)).toBeNull()
  api.restore()
})

test('a save names the version the form was loaded from, and a refused one reloads what is saved', async () => {
  const bodies: unknown[] = []
  let saved = source()
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse({ ...configured(), source: saved }),
    [`PUT ${SOURCE}`]: async (request) => {
      bodies.push(await request.json())
      // Somebody else pointed the environment at another image meanwhile.
      saved = source({
        version: '1.4',
        image: 'ghcr.io/org/api',
        tag: 'stable',
      })
      return jsonResponse(CHANGED, 409)
    },
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Save' })

  await act(async () => {
    fireEvent.click(view.getByRole('switch', { name: 'Paused' }))
  })
  await click(view, 'Save')

  expect(
    await view.findByText('The image source was changed elsewhere')
  ).toBeTruthy()
  expect(
    await view.findByText(
      'Your changes were not saved; make them again if they still apply. The page now shows what is saved.'
    )
  ).toBeTruthy()
  expect(bodies).toEqual([
    {
      version: '1.0',
      image: 'ghcr.io/org/app',
      policy: 'tag',
      tag: 'latest',
      semver_range: null,
      tag_pattern: null,
      interval_seconds: 300,
      paused: true,
    },
  ])
  // What is saved now, not the edit that was refused.
  await waitFor(() =>
    expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe(
      'ghcr.io/org/api'
    )
  )
  expect((view.getByLabelText('Tag') as HTMLInputElement).value).toBe('stable')
  expect(
    view.getByRole('switch', { name: 'Paused' }).getAttribute('aria-checked')
  ).toBe('false')
  expect(button(view, 'Save').disabled).toBe(true)
  api.restore()
})

test('a scan or a removal asked for a source that changed is refused, said so, and reloaded', async () => {
  let saved: ImageSourceResponse | null = source()
  const removals: string[] = []
  const api = mockApi({
    [`GET ${SOURCE}`]: () =>
      jsonResponse(saved ? { ...configured(), source: saved } : notConfigured),
    [`POST ${SOURCE}/sync`]: () => {
      saved = source({ version: '1.1', tag: 'stable' })
      return jsonResponse(CHANGED, 409)
    },
    [`DELETE ${SOURCE}`]: (request) => {
      removals.push(new URL(request.url).search)
      saved = null
      return jsonResponse(CHANGED, 409)
    },
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Deploy again' })

  await click(view, 'Deploy again')
  expect(
    await view.findByText(
      'No scan was requested. The page now shows what is saved.'
    )
  ).toBeTruthy()
  await waitFor(() =>
    expect((view.getByLabelText('Tag') as HTMLInputElement).value).toBe(
      'stable'
    )
  )

  await click(view, 'Stop following')
  await view.findByText('Stop following image ghcr.io/org/app?')
  const buttons = view.getAllByRole('button', { name: 'Stop following' })
  await act(async () => {
    fireEvent.click(buttons[buttons.length - 1])
  })
  expect(
    await view.findByText(
      'It was not removed. The page now shows what is saved.'
    )
  ).toBeTruthy()
  // The removal named the source the dialog showed.
  expect(removals).toEqual(['?version=1.1'])
  // Somebody else had removed it: the page shows that.
  expect(await view.findByRole('button', { name: 'Follow image' })).toBeTruthy()
  api.restore()
})

test('edits survive a refetch that brings another configuration, and cannot be saved over it', async () => {
  let saved = source()
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse({ ...configured(), source: saved }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = renderCard(client)
  await view.findByRole('button', { name: 'Save' })
  await type(view, 'Tag', 'canary')

  // A refetch with only a new scan result changes nothing in the form.
  saved = source({ last_scan_status: 'no_match', last_scan_at: LATER })
  await act(async () => {
    await client.refetchQueries()
  })
  expect(await view.findByText(/No tag matches the policy/)).toBeTruthy()
  expect((view.getByLabelText('Tag') as HTMLInputElement).value).toBe('canary')
  expect(button(view, 'Save').disabled).toBe(false)

  // Somebody else saves another image.
  saved = source({ version: '1.1', image: 'ghcr.io/org/api', tag: 'stable' })
  await act(async () => {
    await client.refetchQueries()
  })

  expect(
    await view.findByText('The image source was changed elsewhere')
  ).toBeTruthy()
  expect(
    view.getByText(/It now follows ghcr\.io\/org\/api:stable/)
  ).toBeTruthy()
  expect((view.getByLabelText('Tag') as HTMLInputElement).value).toBe('canary')
  expect(button(view, 'Save').disabled).toBe(true)
  expect(api.called('PUT', SOURCE)).toBe(false)

  await click(view, 'Load saved')
  expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe(
    'ghcr.io/org/api'
  )
  expect((view.getByLabelText('Tag') as HTMLInputElement).value).toBe('stable')
  expect(view.queryByText('The image source was changed elsewhere')).toBeNull()
  api.restore()
})

test('a configuration changed elsewhere is shown when nothing is being edited', async () => {
  let saved = source()
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse({ ...configured(), source: saved }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = renderCard(client)
  await view.findByRole('button', { name: 'Save' })

  saved = source({ version: '1.1', tag: 'stable' })
  await act(async () => {
    await client.refetchQueries()
  })

  await waitFor(() =>
    expect((view.getByLabelText('Tag') as HTMLInputElement).value).toBe(
      'stable'
    )
  )
  expect(view.queryByText('The image source was changed elsewhere')).toBeNull()
  api.restore()
})

test('the Paused switch says it is not applied until it is saved', async () => {
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(configured()),
    [`PUT ${SOURCE}`]: () =>
      jsonResponse(source({ version: '1.1', paused: true })),
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Save' })
  expect(view.queryByText(/until you save/)).toBeNull()

  await act(async () => {
    fireEvent.click(view.getByRole('switch', { name: 'Paused' }))
  })
  expect(
    view.getByText(
      'Not paused yet: the registry is still checked until you save.'
    )
  ).toBeTruthy()
  // The state panel still says what is true.
  expect(view.queryByText('Paused', { selector: 'span' })).toBeNull()

  await click(view, 'Save')
  await waitFor(() => expect(api.called('PUT', SOURCE)).toBe(true))
  await waitFor(() => expect(view.queryByText(/until you save/)).toBeNull())
  expect(view.getByText('Paused', { selector: 'span' })).toBeTruthy()

  await act(async () => {
    fireEvent.click(view.getByRole('switch', { name: 'Paused' }))
  })
  expect(
    view.getByText('Still paused: the registry is not checked until you save.')
  ).toBeTruthy()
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

test('a removal names the source its dialog was opened for, whatever a later read brings', async () => {
  let saved: ImageSourceResponse = source()
  const removals: string[] = []
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse({ ...configured(), source: saved }),
    [`DELETE ${SOURCE}`]: (request) => {
      removals.push(new URL(request.url).search)
      return jsonResponse(CHANGED, 409)
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = renderCard(client)
  await view.findByRole('button', { name: 'Stop following' })
  await click(view, 'Stop following')
  await view.findByText('Stop following image ghcr.io/org/app?')

  // Somebody else points the same image at another tag while the dialog is
  // open, and a refetch brings it.
  saved = source({ version: '1.1', tag: 'stable' })
  await act(async () => {
    await client.refetchQueries()
  })
  // The page behind the dialog shows the newer configuration by now.
  await waitFor(() =>
    expect(
      (view.getByLabelText('Tag', { selector: 'input' }) as HTMLInputElement)
        .value
    ).toBe('stable')
  )

  const buttons = view.getAllByRole('button', { name: 'Stop following' })
  await act(async () => {
    fireEvent.click(buttons[buttons.length - 1])
  })

  // Asked for the configuration the dialog was opened for, so the server
  // refuses it and the newer one stays.
  await waitFor(() => expect(removals).toEqual(['?version=1.0']))
  expect(
    await view.findByText(
      'It was not removed. The page now shows what is saved.'
    )
  ).toBeTruthy()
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

// The answer to a save replaces what the form holds. Anything typed while it
// was on its way would be thrown away by it, so the fields wait.
test('the fields wait for a save that is on its way', async () => {
  let release: (() => void) | undefined
  const api = mockApi({
    [`GET ${SOURCE}`]: () => jsonResponse(configured()),
    [`PUT ${SOURCE}`]: async () => {
      await new Promise<void>((resolve) => {
        release = resolve
      })
      return jsonResponse(source({ version: '1.1', tag: 'stable' }))
    },
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Save' })
  await type(view, 'Tag', 'stable')
  await click(view, 'Save')
  await waitFor(() => expect(release).toBeDefined())

  for (const label of ['Image', 'Tag']) {
    expect((view.getByLabelText(label) as HTMLInputElement).disabled).toBe(true)
  }
  expect(
    (view.getByRole('switch', { name: 'Paused' }) as HTMLButtonElement).disabled
  ).toBe(true)

  await act(async () => {
    release?.()
  })
  await waitFor(() =>
    expect((view.getByLabelText('Tag') as HTMLInputElement).disabled).toBe(
      false
    )
  )
  expect((view.getByLabelText('Tag') as HTMLInputElement).value).toBe('stable')
  expect(button(view, 'Save').disabled).toBe(true)
  api.restore()
})

// Two people fill the form of an environment that follows nothing. The
// second save was made for "nothing is followed" and is refused; the page
// then shows what the first one saved.
test('a first save refused because somebody followed an image meanwhile shows that image', async () => {
  let saved: ImageSourceResponse | null = null
  const bodies: Array<{ version?: string }> = []
  const api = mockApi({
    [`GET ${SOURCE}`]: () =>
      jsonResponse(saved ? { ...configured(), source: saved } : notConfigured),
    [`PUT ${SOURCE}`]: async (request) => {
      bodies.push((await request.json()) as { version?: string })
      saved = source({
        version: '5.0',
        image: 'ghcr.io/org/api',
        tag: 'stable',
      })
      return jsonResponse(CHANGED, 409)
    },
  })
  const view = renderCard()
  await view.findByRole('button', { name: 'Follow image' })
  await type(view, 'Image', 'ghcr.io/org/app')
  await click(view, 'Follow image')

  expect(
    await view.findByText('The image source was changed elsewhere')
  ).toBeTruthy()
  expect(bodies.map((body) => body.version)).toEqual(['none'])
  await waitFor(() =>
    expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe(
      'ghcr.io/org/api'
    )
  )
  expect(view.getByRole('button', { name: 'Save' })).toBeTruthy()
  api.restore()
})
