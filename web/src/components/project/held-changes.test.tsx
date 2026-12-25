// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, spyOn, test } from 'bun:test'
import {
  MutationCache,
  QueryClient,
  QueryClientProvider,
} from '@tanstack/react-query'
import { act, cleanup, fireEvent, render, within } from '@testing-library/react'
import type { ReactElement } from 'react'
import { MemoryRouter } from 'react-router'
import { toast } from 'sonner'
import type { ProjectResponse } from '@/api/client'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { approvalRequestId, isApprovalRequired } from '@/lib/approvals'
import { CloudSettingsPage } from '@/pages/settings/CloudSettingsPage'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { AddProjectHosting } from './AddProjectHosting'
import { ExternalProjectConfigurator } from './ExternalProjectConfigurator'
import { MonitorProjectForm } from './MonitorProjectForm'
import { ComposeSecuritySettings } from './settings/ComposeSecuritySettings'

installBrowserWindow()
const failed = spyOn(toast, 'error')
afterEach(() => {
  failed.mockClear()
  cleanup()
})

/** The change was recorded and waits for a second person. */
const held = () =>
  jsonResponse(
    {
      title: 'Approval Required',
      detail: 'Another administrator must approve this change',
      error_code: 'APPROVAL_REQUIRED',
      approval_request_id: 41,
    },
    403
  )
const refused = () =>
  jsonResponse({ title: 'Forbidden', detail: 'Refused by the server' }, 403)

const project = { id: 5, slug: 'shop', name: 'Shop' } as ProjectResponse

async function settle() {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 30))
  })
}

async function click(name: RegExp, role = 'button') {
  await act(async () => {
    fireEvent.click(within(document.body).getByRole(role, { name }))
  })
  await settle()
}

async function type(label: string, value: string) {
  await act(async () => {
    fireEvent.change(within(document.body).getByLabelText(label), {
      target: { value },
    })
  })
}

const forms: {
  name: string
  route: string
  reads?: Record<string, () => Response>
  form: ReactElement
  submit: () => Promise<void>
}[] = [
  {
    name: 'the monitoring form',
    route: 'POST /projects',
    form: <MonitorProjectForm />,
    submit: async () => {
      await type('Project name', 'Shop')
      await click(/create monitoring project/i)
    },
  },
  {
    name: 'the external service form',
    route: 'POST /projects',
    form: <ExternalProjectConfigurator onCancel={() => {}} />,
    submit: async () => {
      await type('Service name', 'shop')
      await click(/create service/i)
    },
  },
  {
    name: 'adding hosting',
    route: 'PATCH /projects/5/source',
    form: <AddProjectHosting project={project} />,
    submit: () => click(/continue with docker/i),
  },
  {
    name: 'a Compose security check',
    route: 'PUT /projects/5/compose-security',
    reads: {
      'GET /projects/5/compose-security': () =>
        jsonResponse({
          can_edit: true,
          checks: [
            {
              id: 'privileged',
              group: 'Host access',
              label: 'Privileged containers',
              consequence: 'full access to the host',
            },
          ],
          legacy_migration_pending: false,
          policy: { disabled_checks: ['privileged'] },
        }),
    },
    form: <ComposeSecuritySettings projectId={5} focusCheck="privileged" />,
    submit: () => click(/privileged containers/i, 'switch'),
  },
  {
    name: 'Cloud console access',
    route: 'PATCH /cloud/features',
    reads: {
      'GET /cloud/capability': () => jsonResponse({ configured: true }),
      'GET /cloud/status': () =>
        jsonResponse({
          status: 'linked',
          status_message: 'Linked',
          health: 'healthy',
          health_message: '',
          instance_id: null,
          account_email: null,
          spooled_spans: 0,
          backend_url: 'https://cloud.example.test',
          telemetry_enabled: false,
          backups_enabled: false,
          notifications_enabled: false,
          console_access_enabled: false,
          managed_backup_setup: {
            status: 'disabled',
            message: '',
            ready: false,
          },
        }),
    },
    form: (
      <BreadcrumbProvider>
        <CloudSettingsPage />
      </BreadcrumbProvider>
    ),
    submit: () => click(/console access/i, 'switch'),
  },
]

function alertTexts() {
  return within(document.body)
    .queryAllByRole('alert')
    .map((alert) => alert.textContent)
}

async function send(form: (typeof forms)[number], answer: () => Response) {
  const errors: unknown[] = []
  const api = mockApi({ ...form.reads, [form.route]: answer })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
    // Where App.tsx announces a held change.
    mutationCache: new MutationCache({
      onError: (error) => errors.push(error),
    }),
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>{form.form}</MemoryRouter>
    </QueryClientProvider>
  )
  await settle()
  // What the page says before the change is not about it.
  const before = alertTexts()
  await form.submit()
  expect(api.calls.map((call) => `${call.method} ${call.path}`)).toContain(
    form.route
  )
  const alerts = alertTexts().filter((text) => !before.includes(text))
  api.restore()
  return { errors, alerts }
}

describe('a change that waits for a second person', () => {
  for (const form of forms) {
    test(`${form.name} does not show it as a failure`, async () => {
      const { errors, alerts } = await send(form, held)
      expect(alerts).toEqual([])
      expect(failed).not.toHaveBeenCalled()
      // The app-wide handler can say that it waits, and link to the request.
      expect(errors.map(isApprovalRequired)).toEqual([true])
      expect(errors.map(approvalRequestId)).toEqual([41])
    })

    test(`${form.name} still shows a refusal`, async () => {
      const { alerts } = await send(form, refused)
      expect(alerts.length + failed.mock.calls.length).toBeGreaterThan(0)
    })
  }
})
