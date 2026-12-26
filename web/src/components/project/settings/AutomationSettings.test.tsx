// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type { AutofixCapabilityResponse, ProjectResponse } from '@/api/client'
import { AiAssistantContext } from '@/components/ai/AiAssistantContext-shared'
import type { AiAssistantValue } from '@/components/ai/AiAssistantContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { AutomationSettings } from './AutomationSettings'

installBrowserWindow()
afterEach(cleanup)

function renderPage() {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <AiAssistantContext.Provider
          value={{ openPage: () => {} } as unknown as AiAssistantValue}
        >
          <AutomationSettings
            project={
              {
                id: 17,
                slug: 'synthetic',
                name: 'Synthetic',
              } as ProjectResponse
            }
          />
        </AiAssistantContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const noAgents = () =>
  jsonResponse({ items: [], total: 0, page: 1, page_size: 20 })

/** Autofix set to run on every crash, with or without an owner to act as. */
function autofixOn(ownerProblem: string | null) {
  const capability: AutofixCapabilityResponse = {
    configured: true,
    delivery: 'pull_request',
    source_kind: 'git',
    owner_problem: ownerProblem,
    settings: {
      project_id: 17,
      mode: 'propose',
      min_confidence: 4,
      paused: false,
      protected_paths: [],
      owner_user_id: 3,
      owner_access_recorded: true,
    },
  }
  return mockApi({
    'GET /projects/17/autofix': () => jsonResponse(capability),
    'GET /projects/17/agents': noAgents,
  })
}

/** The Automations section, which holds the "Crash autofix" row. */
async function automations(view: ReturnType<typeof renderPage>) {
  const toggle = await view.findByRole('switch', {
    name: 'Run Crash autofix automatically',
  })
  const list = toggle.closest('#agents')
  if (!list) throw new Error('the switch is not in the automations list')
  return { toggle, text: list.textContent ?? '' }
}

test('the crash autofix row says why automatic incidents are not starting', async () => {
  const api = autofixOn(
    'Autofix for project 17 cannot act as user 3: API key 9 was revoked'
  )
  const { toggle, text } = await automations(renderPage())

  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect(text).toContain('Automatic incidents are not starting.')
  expect(text).toContain('API key 9 was revoked.')
  api.restore()
})

test('the crash autofix row warns of nothing while incidents can start', async () => {
  const api = autofixOn(null)
  const { text } = await automations(renderPage())

  expect(text).toContain('Every new or regressed production crash')
  expect(text).not.toContain('not starting')
  api.restore()
})

test('crash autofix is shown off, not on, when its setting did not load', async () => {
  const api = mockApi({
    'GET /projects/17/autofix': () =>
      jsonResponse({ title: 'Unavailable', status: 503 }, 503),
    'GET /projects/17/agents': noAgents,
  })
  const view = renderPage()

  const toggle = await view.findByRole('switch', {
    name: 'Run Crash autofix automatically',
  })
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  expect(toggle.hasAttribute('disabled')).toBe(true)
  api.restore()
})
