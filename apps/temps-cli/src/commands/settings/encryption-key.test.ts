// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { runWithApi } from '../../lib/mock-api.js'
import { registerSettingsCommands } from './index.js'

const GET = 'GET /settings/encryption-key'
const KEY = {
  state: 'does_not_fit',
  source: '/data/encryption_key',
  since: '2026-01-15T12:30:00Z',
  secrets_opened: 0,
  secrets_tried: 4,
  unopened: ['webhooks.secret'],
}
const run = (answer: unknown, ...flags: string[]) =>
  runWithApi(registerSettingsCommands, ['settings', 'encryption-key', ...flags], { [GET]: answer })

test('says that the key does not fit, where it is read from and what to do', async () => {
  const shown = await run(KEY)
  expect(shown.error).toBeUndefined()
  const text = shown.stdout + shown.stderr
  expect(text).toContain('it opened 0 of 4')
  expect(text).toContain('Put the original key back')
  expect(text).toContain('/data/encryption_key')
  expect(text).toContain('webhooks.secret')
  expect(text).toContain('If it is lost, enter the secrets again')
  // Another key is on record: entering them again does not change that.
  const recorded = await run({ ...KEY, secrets_tried: 0, unopened: [] })
  expect(recorded.stdout + recorded.stderr).toContain('Put the original key back')
  expect(recorded.stdout + recorded.stderr).not.toContain('If it is lost')
})

test('says so when the key is the right one, or nothing tells', async () => {
  const fits = { ...KEY, state: 'confirmed', since: null, secrets_tried: 0, unopened: [] }
  const right = await run(fits)
  expect(right.stdout + right.stderr).toContain('the encryption key of this installation')
  const unknown = await run({ ...fits, state: 'not_confirmed' })
  expect(unknown.stdout + unknown.stderr).toContain('Nothing that is stored shows yet')
})

test('prints the answer as JSON, and reports a refusal', async () => {
  expect(JSON.parse((await run(KEY, '--json')).stdout)).toEqual(KEY)
  const refused = await run(() => Response.json({ title: 'Forbidden', detail: 'needs settings:read' }, { status: 403 }))
  expect(refused.error?.message).toMatch(/needs settings:read/)
})
