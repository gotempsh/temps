// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { runWithApi } from '../../lib/mock-api.js'
import { registerSettingsCommands } from './index.js'

const GET = 'GET /settings/encryption-key'
const KEY = {
  state: 'does_not_fit',
  key: 'local:0123456789abcdef',
  can_be_kept: true,
  refuses_secrets: true,
  started_in_spite_of_the_record: false,
  source: '/data/encryption_key',
  since: '2026-01-15T12:30:00Z',
  secrets_opened: 0,
  secrets_tried: 4,
  unopened: ['webhooks.secret'],
  not_judged: ['git_providers.auth_config'],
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
  expect(text).toContain('local:0123456789abcdef')
  expect(text).toContain('new secrets are not saved')
  expect(text).toContain('temps encryption-key keep')
  expect(text).toContain('git_providers.auth_config')
  // It opens some of them, so it still saves, and it can be the right one.
  const some = await run({ ...KEY, secrets_opened: 3, refuses_secrets: false })
  expect(some.stdout + some.stderr).not.toContain('are not saved')
  expect(some.stdout + some.stderr).toContain('may not be the right encryption key: it opened 3 of 4')
  // Another key is on record: entering them again does not change that.
  const recorded = await run({ ...KEY, secrets_tried: 0, unopened: [], can_be_kept: false })
  expect(recorded.stdout + recorded.stderr).toContain('Put the original key back')
  expect(recorded.stdout + recorded.stderr).not.toContain('If it is lost')
})

test('shows what a server of an earlier release answers', async () => {
  const { state, source, since, secrets_opened, secrets_tried, unopened } = KEY
  const shown = await run({ state, source, since, secrets_opened, secrets_tried, unopened })
  expect(shown.error).toBeUndefined()
  const text = shown.stdout + shown.stderr
  expect(text).toContain('it opened 0 of 4')
  expect(text).toContain('/data/encryption_key')
  expect(text).not.toContain('undefined')
})

test('says which key encrypts new secrets on a server started in spite of the record', async () => {
  const shown = await run({ ...KEY, can_be_kept: false, refuses_secrets: false, started_in_spite_of_the_record: true })
  const text = shown.stdout + shown.stderr
  expect(text).toContain('--start-with-unopened-data-keys')
  expect(text).toContain('encrypted with the key in /data/encryption_key')
  expect(text).not.toContain('keep this one')
})

test('says so when the key is the right one, or was not judged yet', async () => {
  const fits = { ...KEY, state: 'confirmed', since: null, secrets_tried: 0, unopened: [] }
  const right = await run(fits)
  expect(right.stdout + right.stderr).toContain('the encryption key of this installation')
  const unknown = await run({ ...fits, state: 'not_confirmed' })
  expect(unknown.stdout + unknown.stderr).toContain('has not judged its encryption key yet')
})

test('prints the answer as JSON, and reports a refusal', async () => {
  expect(JSON.parse((await run(KEY, '--json')).stdout)).toEqual(KEY)
  const refused = await run(() => Response.json({ title: 'Forbidden', detail: 'needs settings:read' }, { status: 403 }))
  expect(refused.error?.message).toMatch(/needs settings:read/)
})
