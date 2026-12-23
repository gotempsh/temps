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
import type { ComposeHostStatusResponse } from '@/api/client'
import { getComposeStatusQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { ComposeVersionAlert } from './ComposeVersionAlert'

const clients: QueryClient[] = []
afterEach(() => {
  cleanup()
  clients.splice(0).forEach((client) => client.clear())
})

const unsupported: ComposeHostStatusResponse = {
  applicable: true,
  probed: true,
  available: true,
  supported: false,
  version: 'v2.32.4',
  minimum_version: '2.35.0',
  missing_flags: ['--no-env-resolution'],
  problem: 'Docker Compose v2.32.4 does not support --no-env-resolution',
  checked_at: '2026-10-17T00:00:00Z',
}

function renderAlert(status = unsupported) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  clients.push(client)
  client.setQueryData(getComposeStatusQueryKey(), status)
  return {
    client,
    ...render(
      <QueryClientProvider client={client}>
        <ComposeVersionAlert />
      </QueryClientProvider>
    ),
  }
}

test('the warning opens a guide with the detected version and copyable update and verification commands', () => {
  const view = renderAlert()
  fireEvent.click(view.getByRole('button', { name: 'Update Docker Compose' }))
  const dialog = view.getByRole('dialog', { name: 'Update Docker Compose' })
  expect(dialog.textContent).toContain('v2.32.4')
  expect(dialog.textContent).toContain('v2.35.0 or newer')
  // Distribution repositories do not have the plugin: the command adds Docker's
  // first, so it works on a host with only the distribution's Docker.
  const command = dialog.textContent ?? ''
  expect(
    command.indexOf('https://download.docker.com/linux/$ID')
  ).toBeGreaterThan(-1)
  expect(
    command.indexOf(
      'apt-get install -y --no-install-recommends docker-compose-plugin'
    )
  ).toBeGreaterThan(command.indexOf('https://download.docker.com/linux/$ID'))
  // The lists are refreshed before the check, and a Docker source that is
  // already there is never added twice: two keys for one repository break apt.
  // apt says which sources are active: files can be backups or disabled.
  const check = command.indexOf('apt-cache madison docker-compose-plugin')
  expect(check).toBeGreaterThan(command.indexOf('apt-get update'))
  expect(command.indexOf('download[.]docker[.]com')).toBeGreaterThan(check)
  expect(
    command.indexOf('> /etc/apt/sources.list.d/docker.list')
  ).toBeGreaterThan(command.indexOf('download[.]docker[.]com'))
  expect(command).toContain('apt-get update --print-uris | grep -q')
  expect(command).not.toContain('grep -r')
  // The old package goes in the transaction that installs the plugin, so a
  // failed download leaves it in place.
  expect(command).not.toContain('apt-get remove')
  expect(command).toContain('docker-compose-plugin $old')
  expect(dialog.textContent).toContain('docker compose version')
  expect(dialog.textContent).toContain('same user')
  expect(dialog.textContent).toContain('Restart Temps')
  expect(
    view.getByRole('button', { name: 'Copy Compose update command' })
  ).toBeTruthy()
  expect(
    view.getByRole('button', { name: 'Copy Compose version command' })
  ).toBeTruthy()

  fireEvent.click(view.getAllByRole('button', { name: 'Close' })[0])
  expect(view.queryByRole('dialog')).toBeNull()
  expect(view.getByText('Docker Compose needs an upgrade')).toBeTruthy()
})

test('switching installation changes the instructions without offering host package commands inside containers', () => {
  const view = renderAlert()
  fireEvent.click(view.getByRole('button', { name: 'Update Docker Compose' }))
  const dialog = view.getByRole('dialog')

  fireEvent.click(view.getByRole('button', { name: 'Fedora / RHEL' }))
  expect(dialog.textContent).toContain(
    'https://download.docker.com/linux/$os/docker-ce.repo'
  )
  expect(dialog.textContent).toContain(
    'dnf install -y --refresh --setopt=install_weak_deps=False docker-compose-plugin'
  )
  expect(dialog.textContent).toContain(
    'dnf swap -y --refresh --setopt=install_weak_deps=False docker-compose docker-compose-plugin'
  )
  expect(dialog.textContent).not.toContain('dnf remove')
  expect(dialog.textContent).not.toContain('apt-get')

  fireEvent.click(view.getByRole('button', { name: 'Docker Desktop' }))
  expect(dialog.textContent).toContain('Check for updates')
  expect(dialog.textContent).not.toContain('sudo')

  fireEvent.click(view.getByRole('button', { name: 'Temps in Docker' }))
  expect(dialog.textContent).toContain('image that runs Temps')
  expect(dialog.textContent).toContain('persistent volumes')
  expect(dialog.textContent).toContain('inside the container')
  expect(
    view.queryByRole('button', { name: 'Copy Compose update command' })
  ).toBeNull()
})

test('a missing CLI still offers installation help and uses the server minimum version', () => {
  const view = renderAlert({
    ...unsupported,
    available: false,
    version: null,
    problem: null,
    minimum_version: '2.40.0',
  })
  expect(view.getByText('Docker Compose is not available')).toBeTruthy()
  expect(view.queryByText('Docker Compose needs an upgrade')).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Update Docker Compose' }))
  expect(view.getByRole('dialog').textContent).toContain('v2.40.0 or newer')
  expect(view.getByRole('dialog').textContent).not.toContain('Detected version')
})

test('a supported status clears the warning after the restarted server is refreshed', async () => {
  const view = renderAlert()
  await act(async () => {
    view.client.setQueryData(getComposeStatusQueryKey(), {
      ...unsupported,
      supported: true,
      missing_flags: [],
      problem: null,
    })
  })
  await waitFor(() =>
    expect(
      view.queryByRole('button', { name: 'Update Docker Compose' })
    ).toBeNull()
  )
})

test('dismissing the warning hides its update action', () => {
  const view = renderAlert()
  fireEvent.click(
    view.getByRole('button', { name: 'Dismiss Docker Compose warning' })
  )
  expect(
    view.queryByRole('button', { name: 'Update Docker Compose' })
  ).toBeNull()
})
