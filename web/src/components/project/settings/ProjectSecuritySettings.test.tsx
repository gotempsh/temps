// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse, SecurityConfig } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ProjectSecuritySettings } from './ProjectSecuritySettings'

installBrowserWindow()
afterEach(cleanup)

const project = {
  id: 7,
  slug: 'synthetic-api',
  name: 'synthetic-api',
  shield_mode: 'log',
  ai_alert_summaries_enabled: false,
  ai_api_traffic_summary_enabled: false,
  vulnerability_scanning_enabled: false,
  deployment_config: {},
} as unknown as ProjectResponse

function settings(current: ProjectResponse = project) {
  return (
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ProjectSecuritySettings project={current} refetch={() => {}} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

let client = new QueryClient()
function renderSettings(current?: ProjectResponse) {
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(settings(current))
}

const withSecurity = (
  security: SecurityConfig | undefined,
  id = project.id
): ProjectResponse => ({
  ...project,
  id,
  deployment_config: {
    ...project.deployment_config,
    security,
  } as ProjectResponse['deployment_config'],
})

type View = ReturnType<typeof renderSettings>
const HEADERS = 'Enable security headers'
const LIMITS = 'Enable rate limiting'
const option = (view: View, feature: string, name: string) =>
  within(view.getByRole('radiogroup', { name: feature })).getByText(name)
/** The state a feature shows: what it inherits, "Off" or "On". */
const shown = (view: View, feature: string) =>
  view
    .getByRole('radiogroup', { name: feature })
    .querySelector('[aria-checked="true"]')?.textContent
const choose = (view: View, feature: string, name: string) =>
  fireEvent.click(option(view, feature, name))
const clickSave = (view: View) =>
  fireEvent.click(view.getByRole('button', { name: /^Save/ }))

/** Answers saves like the server and records the `security` each one sent. */
function recordSecurity(): unknown[] {
  const sent: unknown[] = []
  mockApi({
    'POST /projects/7/settings': () => jsonResponse(project),
    'PATCH /projects/7/deployment-config': async (request) => {
      const { security } = await request.json()
      sent.push(security)
      return jsonResponse(withSecurity(security))
    },
  })
  return sent
}

test('the page has one Save, enabled by a change in any group and cleared by saving', async () => {
  const saved: unknown[] = []
  let securitySaves = 0
  mockApi({
    'POST /projects/7/settings': async (request) => {
      saved.push(await request.json())
      return jsonResponse(project)
    },
    'PATCH /projects/7/deployment-config': () => {
      securitySaves += 1
      return jsonResponse({})
    },
  })
  const view = renderSettings()

  // One row for the whole form, not one button per group.
  const saves = view.getAllByRole('button', { name: /^Save/ })
  expect(saves).toHaveLength(1)
  const save = saves[0] as HTMLButtonElement
  expect(save.disabled).toBe(true)
  expect(view.getByText('All changes saved')).toBeTruthy()

  fireEvent.click(
    view.getByRole('switch', { name: 'Enable vulnerability scanning' })
  )
  expect(save.disabled).toBe(false)
  expect(view.getByText('You have unsaved changes')).toBeTruthy()

  fireEvent.click(save)
  await waitFor(() => expect(saved).toHaveLength(1))
  expect(saved[0]).toEqual({ vulnerability_scanning_enabled: true })
  await waitFor(() => expect(save.disabled).toBe(true))
  expect(view.getByText('All changes saved')).toBeTruthy()
  // Neither security headers nor rate limiting was touched.
  expect(securitySaves).toBe(0)
})

test('turning on security headers leaves rate limiting alone', async () => {
  const sent = recordSecurity()
  const view = renderSettings()
  expect(shown(view, HEADERS)).toBe('Inherit from global')
  expect(shown(view, LIMITS)).toBe('Inherit from global')

  choose(view, HEADERS, 'On')
  expect(shown(view, LIMITS)).toBe('Inherit from global')
  // Only the fields of the feature that is on.
  expect(view.getByLabelText('Security preset')).toBeTruthy()
  expect(view.queryByLabelText('Max requests per minute')).toBeNull()

  clickSave(view)
  await waitFor(() => expect(sent).toEqual([{ headers: { enabled: true } }]))
})

test('turning on rate limiting leaves security headers alone', async () => {
  const sent = recordSecurity()
  const view = renderSettings()

  choose(view, LIMITS, 'On')
  expect(shown(view, HEADERS)).toBe('Inherit from global')
  expect(view.queryByLabelText('Security preset')).toBeNull()
  fireEvent.change(view.getByLabelText('Max requests per minute'), {
    target: { value: '30' },
  })

  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toEqual({
    rateLimiting: {
      enabled: true,
      maxRequestsPerMinute: 30,
      whitelistIps: [],
      blacklistIps: [],
    },
  })
})

test('turning off one feature of an older configuration keeps the other on', async () => {
  const sent = recordSecurity()
  const stored = {
    enabled: true,
    headers: { preset: 'strict' },
    rateLimiting: { maxRequestsPerMinute: 5 },
  }
  const view = renderSettings(withSecurity(stored))
  expect(shown(view, HEADERS)).toBe('On')
  expect(shown(view, LIMITS)).toBe('On')

  choose(view, LIMITS, 'Off')
  expect(shown(view, HEADERS)).toBe('On')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toEqual({
    ...stored,
    rateLimiting: {
      enabled: false,
      maxRequestsPerMinute: 5,
      whitelistIps: [],
      blacklistIps: [],
    },
  })
})

test('a second save before the refetch keeps what the first one changed', async () => {
  const sent = recordSecurity()
  const view = renderSettings()
  const save = view.getByRole('button', { name: /^Save/ }) as HTMLButtonElement

  choose(view, HEADERS, 'On')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  await waitFor(() => expect(save.disabled).toBe(true))

  // `project` is still the one from before the first save.
  choose(view, LIMITS, 'Off')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({
    headers: { enabled: true },
    rateLimiting: { enabled: false, whitelistIps: [], blacklistIps: [] },
  })
})

test('a failed save stays unsaved, so saving again sends it', async () => {
  const sent: unknown[] = []
  mockApi({
    'PATCH /projects/7/deployment-config': async (request) => {
      const { security } = await request.json()
      sent.push(security)
      return sent.length === 1
        ? jsonResponse({ title: 'Unavailable' }, 503)
        : jsonResponse(withSecurity(security))
    },
  })
  const view = renderSettings()
  const save = view.getByRole('button', { name: /^Save/ }) as HTMLButtonElement

  choose(view, HEADERS, 'On')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  await waitFor(() => expect(save.disabled).toBe(false))
  expect(view.getByText('You have unsaved changes')).toBeTruthy()

  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({ headers: { enabled: true } })
  await waitFor(() => expect(view.getByText('All changes saved')).toBeTruthy())
})

test('a change made while a save is on its way stays and is unsaved', async () => {
  let finish!: () => void
  const pending = new Promise<void>((resolve) => {
    finish = resolve
  })
  const sent: unknown[] = []
  mockApi({
    'PATCH /projects/7/deployment-config': async (request) => {
      const { security } = await request.json()
      sent.push(security)
      if (sent.length === 1) await pending
      return jsonResponse(withSecurity(security))
    },
  })
  const view = renderSettings()
  const save = view.getByRole('button', { name: /^Save/ }) as HTMLButtonElement

  choose(view, HEADERS, 'On')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  choose(view, LIMITS, 'Off')
  finish()
  await waitFor(() => expect(save.disabled).toBe(false))
  expect(shown(view, HEADERS)).toBe('On')
  expect(shown(view, LIMITS)).toBe('Off')

  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({
    headers: { enabled: true },
    rateLimiting: { enabled: false, whitelistIps: [], blacklistIps: [] },
  })
})

test('a project read while a save was on its way does not undo it', async () => {
  let finish!: () => void
  const pending = new Promise<void>((resolve) => {
    finish = resolve
  })
  const at = (seconds: number) =>
    `2026-01-01T00:00:0${seconds}Z` as ProjectResponse['updated_at']
  const sent: unknown[] = []
  mockApi({
    'PATCH /projects/7/deployment-config': async (request) => {
      const { security } = await request.json()
      sent.push(security)
      if (sent.length === 1) await pending
      return jsonResponse({ ...withSecurity(security), updated_at: at(2) })
    },
  })
  const view = renderSettings({ ...project, updated_at: at(0) })
  const save = view.getByRole('button', { name: /^Save/ }) as HTMLButtonElement

  choose(view, LIMITS, 'Off')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  // A refetch that started before the save finished brings the project as it
  // was then.
  view.rerender(settings({ ...project, updated_at: at(1) }))
  finish()
  await waitFor(() => expect(save.disabled).toBe(true))

  choose(view, HEADERS, 'On')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({
    headers: { enabled: true },
    rateLimiting: { enabled: false, whitelistIps: [], blacklistIps: [] },
  })
})

const SCANNING = 'Enable vulnerability scanning'

/** Answers settings saves with the project as saved, recording each body. */
function recordSettings(): unknown[] {
  const sent: unknown[] = []
  let stored = project
  mockApi({
    'POST /projects/7/settings': async (request) => {
      const body = await request.json()
      sent.push(body)
      stored = { ...stored, ...body }
      return jsonResponse(stored)
    },
    'PATCH /projects/7/deployment-config': () =>
      jsonResponse({ title: 'Unavailable' }, 503),
  })
  return sent
}

test('undoing a saved setting before the refetch saves again', async () => {
  const sent = recordSettings()
  const view = renderSettings()
  const save = view.getByRole('button', { name: /^Save/ }) as HTMLButtonElement

  fireEvent.click(view.getByRole('switch', { name: SCANNING }))
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  await waitFor(() => expect(save.disabled).toBe(true))

  // `project` still has scanning off, as before the first save.
  fireEvent.click(view.getByRole('switch', { name: SCANNING }))
  expect(save.disabled).toBe(false)
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({ vulnerability_scanning_enabled: false })
  await waitFor(() => expect(view.getByText('All changes saved')).toBeTruthy())
})

test('a setting saved before the security configuration failed is its baseline', async () => {
  const sent = recordSettings()
  const view = renderSettings()
  const save = view.getByRole('button', { name: /^Save/ }) as HTMLButtonElement

  fireEvent.click(view.getByRole('switch', { name: SCANNING }))
  choose(view, HEADERS, 'On')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  // The settings were saved, the security configuration was not.
  await waitFor(() => expect(save.disabled).toBe(false))
  expect(
    view.getByRole('switch', { name: SCANNING }).getAttribute('aria-checked')
  ).toBe('true')

  // Undoing both: scanning differs from what is saved now, headers do not.
  choose(view, HEADERS, 'Inherit from global')
  fireEvent.click(view.getByRole('switch', { name: SCANNING }))
  expect(save.disabled).toBe(false)
  expect(view.getByText('You have unsaved changes')).toBeTruthy()
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({ vulnerability_scanning_enabled: false })
})

test("a save's answer shows a Shield mode set elsewhere, and a later save keeps it", async () => {
  const settingsSent: unknown[] = []
  let stored = { ...project, shield_mode: 'attack' } as ProjectResponse
  mockApi({
    'POST /projects/7/settings': async (request) => {
      const body = await request.json()
      settingsSent.push(body)
      stored = { ...stored, ...body }
      return jsonResponse(stored)
    },
    'PATCH /projects/7/deployment-config': async (request) => {
      const { security } = await request.json()
      stored = {
        ...stored,
        deployment_config: { security },
      } as ProjectResponse
      return jsonResponse(stored)
    },
  })
  // The page shows Log; another operator has since set Attack.
  const view = renderSettings()
  const shield = () =>
    view
      .getByRole('radiogroup', { name: 'Shield mode' })
      .querySelector('[data-state="checked"]')
      ?.getAttribute('value')
  expect(shield()).toBe('log')

  choose(view, HEADERS, 'On')
  clickSave(view)
  // The answer holds Attack, and the page left Shield alone: it follows.
  await waitFor(() => expect(shield()).toBe('attack'))
  expect(settingsSent).toHaveLength(0)

  fireEvent.click(view.getByRole('switch', { name: SCANNING }))
  clickSave(view)
  await waitFor(() => expect(settingsSent).toHaveLength(1))
  expect(settingsSent[0]).toEqual({ vulnerability_scanning_enabled: true })
})

test('the security save builds on an address the settings answer brought', async () => {
  const blocked = ['198.51.100.7']
  const sent: unknown[] = []
  const limited = withSecurity({ rateLimiting: { enabled: true } })
  mockApi({
    // Another operator blocked an address since the page was read.
    'POST /projects/7/settings': async (request) =>
      jsonResponse({
        ...withSecurity({
          rateLimiting: { enabled: true, blacklistIps: blocked },
        }),
        ...(await request.json()),
      }),
    'PATCH /projects/7/deployment-config': async (request) => {
      const { security } = await request.json()
      sent.push(security)
      return jsonResponse(withSecurity(security))
    },
  })
  const view = renderSettings(limited)
  fireEvent.click(view.getByRole('switch', { name: SCANNING }))
  fireEvent.change(view.getByLabelText('Max requests per minute'), {
    target: { value: '30' },
  })
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toEqual({
    rateLimiting: {
      enabled: true,
      maxRequestsPerMinute: 30,
      whitelistIps: [],
      blacklistIps: blocked,
    },
  })
})

test('an untouched blank limit follows one set elsewhere and stays saved', async () => {
  const at = (seconds: number) =>
    `2026-01-01T00:00:0${seconds}Z` as ProjectResponse['updated_at']
  const sent = recordSecurity()
  const view = renderSettings({
    ...withSecurity({ rateLimiting: { enabled: true } }),
    updated_at: at(0),
  })
  const minute = () =>
    view.getByLabelText('Max requests per minute') as HTMLInputElement
  expect(minute().value).toBe('')
  expect(view.getByText('All changes saved')).toBeTruthy()

  // A refresh brings 20 a minute, set by another operator.
  view.rerender(
    settings({
      ...withSecurity({
        rateLimiting: { enabled: true, maxRequestsPerMinute: 20 },
      }),
      updated_at: at(1),
    })
  )
  await waitFor(() => expect(minute().value).toBe('20'))
  expect(view.getByText('All changes saved')).toBeTruthy()

  fireEvent.change(view.getByLabelText('Max requests per hour'), {
    target: { value: '600' },
  })
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toEqual({
    rateLimiting: {
      enabled: true,
      maxRequestsPerMinute: 20,
      maxRequestsPerHour: 600,
      whitelistIps: [],
      blacklistIps: [],
    },
  })
})

test('a limit typed and cleared again leaves nothing to save', () => {
  const view = renderSettings(withSecurity({ rateLimiting: { enabled: true } }))
  const minute = view.getByLabelText('Max requests per minute')
  fireEvent.change(minute, { target: { value: '30' } })
  expect(view.getByText('You have unsaved changes')).toBeTruthy()
  fireEvent.change(minute, { target: { value: '' } })
  expect(view.getByText('All changes saved')).toBeTruthy()
})

test('a limit left behind Inherit does not ride along with one set elsewhere', async () => {
  const sent: unknown[] = []
  mockApi({
    // Another operator turned rate limiting on at 20 a minute meanwhile.
    'POST /projects/7/settings': async (request) =>
      jsonResponse({
        ...withSecurity({
          rateLimiting: { enabled: true, maxRequestsPerMinute: 20 },
        }),
        ...(await request.json()),
      }),
    'PATCH /projects/7/deployment-config': async (request) => {
      const { security } = await request.json()
      sent.push(security)
      return jsonResponse(withSecurity(security))
    },
  })
  const view = renderSettings()
  const minute = () =>
    view.getByLabelText('Max requests per minute') as HTMLInputElement

  choose(view, LIMITS, 'On')
  fireEvent.change(minute(), { target: { value: '30' } })
  choose(view, LIMITS, 'Inherit from global')
  fireEvent.click(view.getByRole('switch', { name: SCANNING }))
  clickSave(view)

  await waitFor(() => expect(shown(view, LIMITS)).toBe('On'))
  expect(minute().value).toBe('20')
  await waitFor(() => expect(view.getByText('All changes saved')).toBeTruthy())
  // Only scanning was changed: rate limiting is not saved at all.
  expect(sent).toEqual([])
})

test('switching to another project shows its own switches', () => {
  const view = renderSettings(
    withSecurity({
      headers: { enabled: true },
      rateLimiting: { enabled: false },
    })
  )
  choose(view, HEADERS, 'Off')

  view.rerender(settings(withSecurity({ rateLimiting: { enabled: true } }, 8)))
  expect(shown(view, HEADERS)).toBe('Inherit from global')
  expect(shown(view, LIMITS)).toBe('On')
})
