// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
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

function settings(shown: ProjectResponse = project) {
  return (
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ProjectSecuritySettings project={shown} refetch={() => {}} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

let client = new QueryClient()
function renderSettings(shown?: ProjectResponse) {
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(settings(shown))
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
const headersSwitch = (view: View) =>
  view.getByRole('combobox', { name: 'Enable security headers' })
const limitsSwitch = (view: View) =>
  view.getByRole('combobox', { name: 'Enable rate limiting' })
function choose(view: View, trigger: HTMLElement, option: string) {
  fireEvent.keyDown(trigger, { key: 'ArrowDown' })
  fireEvent.keyDown(view.getByRole('option', { name: option }), {
    key: 'Enter',
  })
}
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
  expect(headersSwitch(view).textContent).toContain('Inherit from global')
  expect(limitsSwitch(view).textContent).toContain('Inherit from global')

  choose(view, headersSwitch(view), 'On')
  expect(limitsSwitch(view).textContent).toContain('Inherit from global')
  // Only the fields of the feature that is on.
  expect(view.getByLabelText('Security preset')).toBeTruthy()
  expect(view.queryByLabelText('Max requests per minute')).toBeNull()

  clickSave(view)
  await waitFor(() => expect(sent).toEqual([{ headers: { enabled: true } }]))
})

test('turning on rate limiting leaves security headers alone', async () => {
  const sent = recordSecurity()
  const view = renderSettings()

  choose(view, limitsSwitch(view), 'On')
  expect(headersSwitch(view).textContent).toContain('Inherit from global')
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
  expect(headersSwitch(view).textContent).toContain('On')
  expect(limitsSwitch(view).textContent).toContain('On')

  choose(view, limitsSwitch(view), 'Off')
  expect(headersSwitch(view).textContent).toContain('On')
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

  choose(view, headersSwitch(view), 'On')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(1))
  await waitFor(() => expect(save.disabled).toBe(true))

  // `project` is still the one from before the first save.
  choose(view, limitsSwitch(view), 'Off')
  clickSave(view)
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({
    headers: { enabled: true },
    rateLimiting: { enabled: false, whitelistIps: [], blacklistIps: [] },
  })
})

test('switching to another project shows its own switches', () => {
  const view = renderSettings(
    withSecurity({
      headers: { enabled: true },
      rateLimiting: { enabled: false },
    })
  )
  choose(view, headersSwitch(view), 'Off')

  view.rerender(settings(withSecurity({ rateLimiting: { enabled: true } }, 8)))
  expect(headersSwitch(view).textContent).toContain('Inherit from global')
  expect(limitsSwitch(view).textContent).toContain('On')
})
