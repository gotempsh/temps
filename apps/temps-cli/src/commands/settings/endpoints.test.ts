// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { runWithApi } from '../../lib/mock-api.js'
import { registerSettingsEndpoints } from './endpoints.js'

describe('settings oidc update-provider', () => {
  const ROUTE = 'PATCH /admin/oidc/providers/8'
  const edit = ['settings', 'oidc', 'update-provider', '8', '--issuer-url', 'https://new-idp.example.test']
  const server = (_url: URL, body: unknown) =>
    (body as { unlink_users?: boolean }).unlink_users
      ? { id: 8, issuer_url: 'https://new-idp.example.test' }
      : new Response(
          JSON.stringify({
            type: 'https://temps.sh/probs/oidc-provider-change-unlinks-users',
            title: 'Users Would Be Unlinked',
            status: 409,
            detail: '3 linked user(s) would be unlinked. Nothing was saved. Set unlink_users (--unlink-users in the CLI).',
            linked_users: 3,
          }),
          { status: 409, headers: { 'Content-Type': 'application/problem+json' } },
        )

  test('an edit that would unlink users fails with their number and the flag that accepts it', async () => {
    const run = await runWithApi(registerSettingsEndpoints, edit, { [ROUTE]: server })
    expect(run.exitCode !== 0 || run.error !== undefined).toBe(true)
    const shown = `${run.stdout}${run.stderr}${run.error?.message ?? ''}`
    expect(shown).toContain('3 linked user(s)')
    expect(shown).toContain('--unlink-users')
    expect(run.bodies[0]?.body).toEqual({ issuer_url: 'https://new-idp.example.test' })
  })

  test('--unlink-users accepts it', async () => {
    const run = await runWithApi(registerSettingsEndpoints, [...edit, '--unlink-users'], { [ROUTE]: server })
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({ issuer_url: 'https://new-idp.example.test', unlink_users: true })
  })
})
