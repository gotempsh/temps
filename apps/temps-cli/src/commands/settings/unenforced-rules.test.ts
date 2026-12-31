// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { runWithApi } from '../../lib/mock-api.js'
import { registerSettingsCommands } from './index.js'

const RULE = { key: 'work-hours', label: 'Deployments in work hours', since: '2026-01-15T12:30:00Z' }
const LIST = 'GET /settings/unenforced-rules'
const DISMISS = 'DELETE /settings/unenforced-rules/work-hours'

test('lists what is not enforced, with the name to dismiss it by', async () => {
  const run = await runWithApi(registerSettingsCommands, ['settings', 'unenforced-rules'], { [LIST]: { rules: [RULE] } })
  expect(run.error).toBeUndefined()
  expect(run.requests).toEqual([LIST])
  expect(run.stdout + run.stderr).toContain('Deployments in work hours (work-hours)')
})

test('says so when there is nothing to warn about', async () => {
  const run = await runWithApi(registerSettingsCommands, ['settings', 'unenforced-rules'], { [LIST]: { rules: [] } })
  expect(run.stdout + run.stderr).toContain('No rule is set without a plugin')
})

test('dismisses one, and reports a refusal with the reason', async () => {
  const argv = ['settings', 'unenforced-rules', '--dismiss', 'work-hours', '--json']
  const done = await runWithApi(registerSettingsCommands, argv, {
    [LIST]: { rules: [] },
    [DISMISS]: () => new Response(null, { status: 204 }),
  })
  expect(done.requests).toEqual([DISMISS, LIST])
  expect(JSON.parse(done.stdout)).toEqual({ rules: [] })
  const refused = await runWithApi(registerSettingsCommands, argv, {
    [DISMISS]: () => Response.json({ title: 'Rule Is Enforced', detail: 'turn it off where it was set' }, { status: 409 }),
  })
  expect(refused.error?.message).toMatch(/turn it off where it was set/)
  expect(refused.requests).toEqual([DISMISS])
})
