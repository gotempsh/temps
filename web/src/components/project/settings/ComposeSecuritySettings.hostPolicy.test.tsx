// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ComposeSecuritySettings } from './ComposeSecuritySettings'

installBrowserWindow()
afterEach(cleanup)

const checks = [
  {
    id: 'privileged',
    group: 'Runtime',
    label: 'Block privileged containers',
    consequence: 'Run containers with full host access.',
  },
  {
    id: 'gpu',
    group: 'Runtime',
    label: 'Block GPU access',
    consequence: 'Give containers the host GPUs.',
  },
]

function renderWith(body: Record<string, unknown>) {
  const sent: unknown[] = []
  const api = mockApi({
    'GET /projects/1/compose-security': () => jsonResponse(body),
    'PUT /projects/1/compose-security': async (request) => {
      sent.push(await request.json())
      return jsonResponse(body)
    },
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <ComposeSecuritySettings projectId={1} focusCheck="Block" />
    </QueryClientProvider>
  )
  return { api, sent }
}

test('a check pinned by the host policy is locked on, and an inactive exception says so', async () => {
  renderWith({
    checks,
    policy: { disabled_checks: ['privileged'] },
    can_edit: true,
    legacy_migration_pending: false,
    host_pinned_checks: ['privileged'],
    inactive_exceptions: ['privileged'],
    host_policy_notice:
      'Pinned by the host policy on control-plane. Edit the file and restart.',
  })

  expect(await screen.findByText('Pinned · exception inactive')).toBeTruthy()
  expect(screen.getByText(/1 saved exception no longer applies/)).toBeTruthy()
  expect(
    screen.getByText(/Pinned by the host policy on control-plane/)
  ).toBeTruthy()
  // The pinned switch is on and cannot be changed; the free one can.
  const pinned = screen.getByRole('switch', {
    name: 'Block privileged containers',
  })
  expect(pinned.getAttribute('aria-checked')).toBe('true')
  expect(pinned.hasAttribute('disabled')).toBe(true)
  const free = screen.getByRole('switch', { name: 'Block GPU access' })
  expect(free.hasAttribute('disabled')).toBe(false)
  // The inactive exception does not count as a disabled check.
  expect(screen.queryByText(/disabled$/)).toBeNull()
})

test('an unrelated save keeps the exception the host policy suspends', async () => {
  const { sent } = renderWith({
    checks,
    policy: { disabled_checks: ['privileged', 'gpu'] },
    can_edit: true,
    legacy_migration_pending: false,
    host_pinned_checks: ['privileged'],
    inactive_exceptions: ['privileged'],
    host_policy_notice: 'Pinned by the host policy on control-plane.',
  })

  const free = await screen.findByRole('switch', { name: 'Block GPU access' })
  // Turning a check back on saves without a confirmation.
  fireEvent.click(free)
  await screen.findByText('Pinned · exception inactive')
  for (let i = 0; i < 20 && sent.length === 0; i++) {
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
  expect(sent).toEqual([
    {
      policy: { disabled_checks: ['privileged'] },
      expected_policy: { disabled_checks: ['privileged', 'gpu'] },
      acknowledge_risks: false,
    },
  ])
})

test('a suspended exception is removed only by asking for exactly that', async () => {
  const { sent } = renderWith({
    checks,
    policy: { disabled_checks: ['privileged', 'gpu'] },
    can_edit: true,
    legacy_migration_pending: false,
    host_pinned_checks: ['privileged'],
    inactive_exceptions: ['privileged'],
    host_policy_notice: 'Pinned by the host policy on control-plane.',
  })

  // Only the suspended one offers it; the others have their switch.
  const remove = await screen.findByRole('button', {
    name: 'Remove the saved exception for Block privileged containers',
  })
  expect(screen.getAllByText('Remove exception')).toHaveLength(1)
  fireEvent.click(remove)
  for (let i = 0; i < 20 && sent.length === 0; i++) {
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
  expect(sent).toEqual([
    {
      policy: { disabled_checks: ['gpu'] },
      expected_policy: { disabled_checks: ['privileged', 'gpu'] },
      acknowledge_risks: false,
    },
  ])
})

test('without edit rights a suspended exception cannot be removed', async () => {
  renderWith({
    checks,
    policy: { disabled_checks: ['privileged'] },
    can_edit: false,
    legacy_migration_pending: false,
    host_pinned_checks: ['privileged'],
    inactive_exceptions: ['privileged'],
    host_policy_notice: 'Pinned by the host policy on control-plane.',
  })
  expect(await screen.findByText('Pinned · exception inactive')).toBeTruthy()
  expect(screen.queryByText('Remove exception')).toBeNull()
})

test('completing a legacy migration changes no exception', async () => {
  const { sent } = renderWith({
    checks,
    policy: { disabled_checks: ['privileged', 'gpu'] },
    can_edit: true,
    legacy_migration_pending: true,
    host_pinned_checks: ['privileged'],
    inactive_exceptions: ['privileged'],
    host_policy_notice: 'Pinned by the host policy on control-plane.',
  })

  fireEvent.click(
    await screen.findByRole('checkbox', {
      name: /I have reviewed the exceptions/,
    })
  )
  fireEvent.click(
    screen.getByRole('button', { name: 'Complete legacy migration' })
  )
  for (let i = 0; i < 20 && sent.length === 0; i++) {
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
  expect(sent).toEqual([
    {
      policy: { disabled_checks: ['privileged', 'gpu'] },
      expected_policy: { disabled_checks: ['privileged', 'gpu'] },
      acknowledge_risks: false,
      acknowledge_legacy_migration: true,
    },
  ])
})

test('without a host policy every check is the project’s to decide', async () => {
  renderWith({
    checks,
    policy: { disabled_checks: ['gpu'] },
    can_edit: true,
    legacy_migration_pending: false,
    host_pinned_checks: [],
    inactive_exceptions: [],
    host_policy_notice: null,
  })

  expect(await screen.findByText('Disabled')).toBeTruthy()
  expect(screen.queryByText(/Pinned/)).toBeNull()
  expect(screen.queryByText(/no longer appl/)).toBeNull()
  expect(
    screen
      .getByRole('switch', { name: 'Block privileged containers' })
      .hasAttribute('disabled')
  ).toBe(false)
})
