// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `network-policy allow` end to end, against a fake server: what it asks, and
 * which stream it says it on.
 */
import { afterEach, beforeEach, expect, spyOn, test } from 'bun:test'
import { Command } from 'commander'
import * as prompts from '../../ui/prompts.js'
import { registerRecordedDestinationCommands } from './recorded.js'

const PROPOSAL = {
  subject_kind: 'deployment',
  subject_id: 7,
  project_id: 1,
  recording: true,
  recording_since: null,
  window_start: '2026-01-01T00:00:00Z',
  egress_profile: 'open',
  destinations: [
    {
      host: 'api.example.com',
      address: '203.0.113.7',
      port: 443,
      connections: 3,
      first_seen: '2026-01-01T00:00:00Z',
      last_seen: '2026-01-01T00:00:00Z',
      already_allowed: false,
      host_addresses: 1,
    },
  ],
  truncated: false,
  warnings: [{ code: 'recording_short', message: 'Recorded for only 2 days.' }],
}

const realFetch = globalThis.fetch
const savedEnv = { token: process.env.TEMPS_TOKEN, url: process.env.TEMPS_API_URL }
const spies: { mockRestore: () => void }[] = []
let stdout: string[] = []
let stderr: string[] = []
let applied: number
let asked: prompts.ConfirmPromptOptions[]
/** What stood on stderr when the question was asked. */
let known: string
let answer: boolean

beforeEach(() => {
  stdout = []
  stderr = []
  applied = 0
  asked = []
  known = ''
  answer = true
  process.env.TEMPS_TOKEN = 'tk_test'
  process.env.TEMPS_API_URL = 'http://temps.test'
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const request = new Request(input, init)
    if (!new URL(request.url).pathname.endsWith('/network-policy/subjects/deployment/7/egress-proposal')) {
      return new Response('no route', { status: 599 })
    }
    if (request.method === 'GET') return Response.json(PROPOSAL)
    applied += 1
    return Response.json({ created: [{ id: 1 }], already_allowed: 0 })
  }) as typeof fetch
  const into = (lines: string[]) => (...args: unknown[]) => {
    lines.push(args.map(String).join(' '))
  }
  spies.push(spyOn(console, 'log').mockImplementation(into(stdout)))
  spies.push(spyOn(console, 'warn').mockImplementation(into(stderr)))
  spies.push(spyOn(console, 'error').mockImplementation(into(stderr)))
  spies.push(
    spyOn(prompts, 'promptConfirm').mockImplementation(async (options) => {
      asked.push(options)
      known = stderr.join('\n')
      return answer
    }),
  )
})

afterEach(() => {
  globalThis.fetch = realFetch
  for (const s of spies.splice(0)) s.mockRestore()
  if (savedEnv.token === undefined) delete process.env.TEMPS_TOKEN
  else process.env.TEMPS_TOKEN = savedEnv.token
  if (savedEnv.url === undefined) delete process.env.TEMPS_API_URL
  else process.env.TEMPS_API_URL = savedEnv.url
})

async function allow(...argv: string[]) {
  const program = new Command()
  program.exitOverride()
  registerRecordedDestinationCommands(program)
  await program.parseAsync(['allow', '7', '--all', ...argv], { from: 'user' })
}

test('--json asks on stderr, after saying what is allowed and what may be missing', async () => {
  await allow('--json')
  expect(asked).toHaveLength(1)
  expect(asked[0]?.toStderr).toBe(true)
  expect(known).toContain('Recorded for only 2 days.')
  expect(known).toContain('203.0.113.7 port 443 (api.example.com)')
  expect(applied).toBe(1)
  expect(JSON.parse(stdout.join('\n'))).toEqual({
    created: [{ id: 1 }],
    already_allowed: 0,
    warnings: PROPOSAL.warnings,
  })
})

test('--yes skips the question and not the warnings', async () => {
  await allow('--json', '--yes')
  expect(asked).toHaveLength(0)
  expect(stderr.join('\n')).toContain('Recorded for only 2 days.')
  expect(applied).toBe(1)
})

test('without a yes nothing is allowed', async () => {
  answer = false
  await allow()
  expect(applied).toBe(0)
})

test('the hint to restrict says how to keep an ingress profile', async () => {
  await allow('--yes')
  const said = stdout.join('\n')
  expect(said).toContain('profile set deployment 7 --egress restricted')
  expect(said).toContain('--ingress')
})
