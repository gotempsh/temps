// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Drives `drop` end to end against a stubbed `fetch`: what it reports and
 * how it exits for the deployment its upload started.
 */

import { afterEach, beforeEach, expect, spyOn, test } from 'bun:test'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { drop } from './drop'

const realFetch = globalThis.fetch
const savedEnv = { token: process.env.TEMPS_TOKEN, url: process.env.TEMPS_API_URL }
const spies: { mockRestore: () => void }[] = []
let printed: string[] = []
let requests: string[] = []
let exitCode: typeof process.exitCode
let source: string
/** The state of the deployment the upload answers with. */
let uploadedState = 'pending'
/** A Problem the upload answers with instead of its deployment. */
let uploadProblem: { title: string; detail: string; status: number } | undefined

beforeEach(async () => {
  uploadProblem = undefined
  printed = []
  requests = []
  exitCode = process.exitCode ?? 0
  process.exitCode = 0
  source = await mkdtemp(join(tmpdir(), 'temps-drop-flow-'))
  await writeFile(join(source, 'index.html'), '<h1>ok</h1>')
  process.env.TEMPS_TOKEN = 'tk_test'
  process.env.TEMPS_API_URL = 'http://temps.test'
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const request = new Request(input, init)
    const path = new URL(request.url).pathname
    requests.push(`${request.method} ${path}`)
    if (request.method === 'POST' && path.endsWith('/drop/inspect')) {
      return Response.json({
        suggestedName: 'shop',
        candidates: [
          {
            directory: '/',
            preset: 'nodejs',
            label: 'Node.js',
            confidence: 'high',
            reason: 'package.json',
            isStatic: false,
          },
        ],
      })
    }
    if (request.method === 'POST' && path.endsWith('/projects')) {
      return Response.json({ id: 9, slug: 'shop', name: 'shop' }, { status: 201 })
    }
    if (request.method === 'GET' && path.endsWith('/projects/9/environments')) {
      return Response.json([{ id: 12, name: 'production' }])
    }
    const uploaded = {
      id: 77,
      project_id: 9,
      environment_id: 12,
      slug: 'shop-77',
      state: uploadedState,
      source_type: 'uploaded_source',
      created_at: '2026-01-01T00:00:00Z',
    }
    if (request.method === 'GET' && path.includes('/projects/9/environments/12/deploy/source/')) {
      return Response.json(uploaded)
    }
    if (
      uploadProblem &&
      request.method === 'POST' &&
      path.endsWith('/projects/9/environments/12/deploy/source')
    ) {
      return Response.json(uploadProblem, {
        status: uploadProblem.status,
        headers: { 'Content-Type': 'application/problem+json' },
      })
    }
    if (request.method === 'POST' && path.endsWith('/projects/9/environments/12/deploy/source')) {
      return Response.json(
        {
          id: 77,
          project_id: 9,
          environment_id: 12,
          slug: 'shop-77',
          state: uploadedState,
          source_type: 'uploaded_source',
          created_at: '2026-01-01T00:00:00Z',
        },
        { status: 202 }
      )
    }
    return new Response('no route', { status: 599 })
  }) as typeof fetch
  const capture = (...args: unknown[]) => {
    printed.push(args.map(String).join(' '))
  }
  spies.push(spyOn(console, 'log').mockImplementation(capture))
  spies.push(spyOn(console, 'warn').mockImplementation(capture))
  spies.push(spyOn(console, 'error').mockImplementation(capture))
  spies.push(spyOn(process.stdout, 'write').mockImplementation(((chunk: unknown) => {
    printed.push(String(chunk))
    return true
  }) as typeof process.stdout.write))
  spies.push(spyOn(process.stderr, 'write').mockImplementation(((chunk: unknown) => {
    printed.push(String(chunk))
    return true
  }) as typeof process.stderr.write))
})

afterEach(async () => {
  globalThis.fetch = realFetch
  for (const spy of spies.splice(0)) spy.mockRestore()
  process.exitCode = exitCode
  await rm(source, { recursive: true, force: true })
  if (savedEnv.token === undefined) delete process.env.TEMPS_TOKEN
  else process.env.TEMPS_TOKEN = savedEnv.token
  if (savedEnv.url === undefined) delete process.env.TEMPS_API_URL
  else process.env.TEMPS_API_URL = savedEnv.url
})

// A retried upload can be answered with a deployment that already failed
// before it started (kept as failed under its upload_request_id). `--no-wait`
// must say so and exit non-zero, not report it running in the background.
test('drop --no-wait reports an upload whose deployment already failed, and exits non-zero', async () => {
  uploadedState = 'failed'
  await drop(source, { wait: false })

  const output = printed.join('\n')
  expect(process.exitCode).toBe(1)
  expect(output).toContain('shop-77 failed before it started')
  expect(output).not.toContain('running in the background')
  // The failed deployment stays visible in the project: nothing is removed.
  expect(requests.some((request) => request.startsWith('DELETE'))).toBe(false)
})

test('drop --no-wait reports a started deployment as running', async () => {
  uploadedState = 'pending'
  await drop(source, { wait: false })

  expect(process.exitCode).toBe(0)
  expect(printed.join('\n')).toContain('running in the background')
})

// Astra on #2572: the upload is answered with a 500 Problem naming why it
// failed (a linked service could not be provisioned), and the lookup finds
// the deployment it committed already failed. The Problem is the reason, so
// it is printed, not dropped for a bare "failed before it started".
test('drop prints the server\'s reason when the upload failed and its deployment did too', async () => {
  uploadedState = 'failed'
  uploadProblem = {
    title: 'Service Provisioning Failed',
    detail: 'Service 41 (postgres-main) failed to start: container exited with code 1',
    status: 500,
  }
  await drop(source, { wait: false })

  const output = printed.join('\n')
  expect(process.exitCode).toBe(1)
  // The 500 was checked against the server before it was reported.
  expect(
    requests.some((request) => request.startsWith('GET') && request.includes('/deploy/source/'))
  ).toBe(true)
  expect(output).toContain('shop-77 failed before it started')
  expect(output).toContain('Service 41 (postgres-main) failed to start: container exited with code 1')
})
