// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, spyOn, test } from 'bun:test'
import { runWithApi, type MockRunOptions } from '../../lib/mock-api.js'
import * as prompts from '../../ui/prompts.js'
import { parseExpiry, registerRegistryLoginsCommands } from './index.js'

const LOGIN = {
  id: 7,
  name: 'CI robot',
  registry: 'registry.example.com',
  plain_http: false,
  username: 'robot',
  has_password: true,
  enabled: true,
  from_settings: false,
  status: 'unchecked',
  revision: 1,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}
const CHECK = 'POST /registry-logins/7/check'

function run(argv: string[], routes: Record<string, unknown>, options?: MockRunOptions) {
  return runWithApi(registerRegistryLoginsCommands, ['registry-logins', ...argv], routes, options)
}

describe('registry-logins', () => {
  test('adding one limits it to the projects given and tries it', async () => {
    const result = await run(
      ['add', 'registry.example.com', '-u', 'robot', '--password', 's3cret-one', '-p', '4', '9', '--expires', '2030-01-31'],
      { 'POST /registry-logins': LOGIN, [CHECK]: { ...LOGIN, project_ids: [4, 9], status: 'rejected' } },
    )

    expect(result.error).toBeUndefined()
    expect(result.bodies[0]).toEqual({
      request: 'POST /registry-logins',
      body: {
        registry: 'registry.example.com',
        username: 'robot',
        password: 's3cret-one',
        project_ids: [4, 9],
        expires_at: '2030-01-31T23:59:59.000Z',
      },
    })
    expect(result.requests).toContain(CHECK)
    const printed = result.stdout + result.stderr
    expect(printed).toContain('4, 9')
    expect(printed).toContain('does not accept this login')
    expect(printed).not.toContain('s3cret-one')
  })

  test('a login that was saved is not reported as failed when the check fails', async () => {
    const result = await run(['add', 'registry.example.com', '-u', 'robot', '--password', 'x', '--json'], {
      'POST /registry-logins': LOGIN,
    })

    expect(result.error).toBeUndefined()
    expect(JSON.parse(result.stdout).id).toBe(7)
  })

  test('updating sends only what was given, and null to lift a limit', async () => {
    const result = await run(['update', '7', '--all-projects', '--expires', 'never', '--expected-revision', '3'], {
      'PATCH /registry-logins/7': LOGIN,
      [CHECK]: { ...LOGIN, status: 'working' },
    })

    expect(result.error).toBeUndefined()
    expect(result.bodies[0]?.body).toEqual({ project_ids: null, expires_at: null, expected_revision: 3 })
  })

  test('options that contradict each other, or none, are refused before any request', async () => {
    for (const argv of [['--project', '4', '--all-projects'], ['--enable', '--disable'], []]) {
      const result = await run(['update', '7', ...argv], {})
      expect(result.error ?? result.stderr).toBeTruthy()
      expect(result.requests).toEqual([])
    }
  })

  test('a refused login makes the check command fail', async () => {
    const result = await run(['check', '7'], { [CHECK]: { ...LOGIN, status: 'rejected', status_detail: 'no' } })

    expect(result.stdout).toContain('rejected by the registry')
    expect(result.exitCode).toBe(1)
  })

  test('the list says what no login means', async () => {
    const result = await run(['list'], { 'GET /registry-logins': { items: [], total: 0, page: 1, page_size: 20 } })

    expect(result.stdout + result.stderr).toContain('pulled without a login')
  })

  test('a page past the last one is not an empty list', async () => {
    const result = await run(['list', '--page', '9'], {
      'GET /registry-logins': { items: [], total: 3, page: 9, page_size: 20 },
    })

    expect(result.stdout).toContain('Page 9 is past the last one')
    expect(result.stdout).not.toContain('None yet')
  })

  test('deleting with a yes needs no permission to read the login', async () => {
    const result = await run(['remove', '7', '--yes', '--json'], { 'DELETE /registry-logins/7': {} })

    expect(result.error).toBeUndefined()
    expect(result.requests).toEqual(['DELETE /registry-logins/7'])
    expect(JSON.parse(result.stdout)).toEqual({ deleted: 7 })
  })

  test('deleting without a yes names the registry and asks', async () => {
    const result = await run(['remove', '7'], { 'GET /registry-logins/7': LOGIN }, { stdin: '' })

    expect(result.requests).toEqual(['GET /registry-logins/7'])
    expect(result.stderr).toContain('registry.example.com')
    expect(result.error?.message).toContain('--yes')
  })

  test('with --json the questions stay off stdout', async () => {
    const asked: Array<boolean | undefined> = []
    const password = spyOn(prompts, 'promptPassword').mockImplementation(async (options) => {
      asked.push(options.toStderr)
      return 'typed'
    })
    const confirm = spyOn(prompts, 'promptConfirm').mockImplementation(async (options) => {
      asked.push(options.toStderr)
      return false
    })
    try {
      const added = await run(['add', 'registry.example.com', '-u', 'robot', '--json'], {
        'POST /registry-logins': LOGIN,
        [CHECK]: LOGIN,
      })
      expect(JSON.parse(added.stdout).id).toBe(7)
      const kept = await run(['remove', '7', '--json'], { 'GET /registry-logins/7': LOGIN })
      expect(kept.stdout).toBe('')
      expect(kept.exitCode).toBe(1)
      expect(kept.requests).toEqual(['GET /registry-logins/7'])
    } finally {
      password.mockRestore()
      confirm.mockRestore()
    }
    expect(asked).toEqual([true, true])
  })

  test('an expiry is a real date', () => {
    expect(parseExpiry('2027-02-28')).toBe('2027-02-28T23:59:59.000Z')
    expect(parseExpiry('NEVER')).toBeNull()
    for (const wrong of ['soon', '2027-02-30', '']) expect(() => parseExpiry(wrong)).toThrow('--expires must be a date')
  })
})
