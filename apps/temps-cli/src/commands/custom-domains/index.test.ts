// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import { buildCustomDomainUpdateBody, customDomainTimestamp, defaultEnvironment, redirectStatusLabel, registerCustomDomainsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

test('custom domain timestamps are read as ISO 8601', () => {
  expect(customDomainTimestamp('2026-12-03T06:07:15Z').toISOString()).toBe('2026-12-03T06:07:15.000Z')
})

describe('buildCustomDomainUpdateBody', () => {
  test('produces an empty body when no options are provided', () => {
    expect(buildCustomDomainUpdateBody({})).toEqual({})
  })

  test('includes only the fields that were actually passed', () => {
    expect(buildCustomDomainUpdateBody({ domain: 'new.example.com' })).toEqual({
      domain: 'new.example.com',
    })
  })

  test('parses environment id and status code to numbers', () => {
    const body = buildCustomDomainUpdateBody({ environmentId: '3', statusCode: '301' })
    expect(body).toEqual({ environment_id: 3, status_code: 301 })
  })

  test('clears branch to null on an explicit empty string rather than dropping it', () => {
    // Distinguishes "unset this field" (empty string) from "leave it alone"
    // (flag omitted) — omitted fields never appear in the body at all.
    expect(buildCustomDomainUpdateBody({ branch: '' })).toEqual({ branch: null })
    expect(buildCustomDomainUpdateBody({})).toEqual({})
  })

  test('clears redirect_to to null on an explicit empty string', () => {
    expect(buildCustomDomainUpdateBody({ redirectTo: '' })).toEqual({ redirect_to: null })
  })

  test('passes a real branch and redirect target through untouched', () => {
    const body = buildCustomDomainUpdateBody({ branch: 'main', redirectTo: 'https://example.com' })
    expect(body).toEqual({ branch: 'main', redirect_to: 'https://example.com' })
  })

  test('combines every field when all options are supplied', () => {
    const body = buildCustomDomainUpdateBody({
      domain: 'new.example.com',
      environmentId: '2',
      branch: 'staging',
      redirectTo: 'https://target.example.com',
      statusCode: '308',
    })
    expect(body).toEqual({
      domain: 'new.example.com',
      environment_id: 2,
      branch: 'staging',
      redirect_to: 'https://target.example.com',
      status_code: 308,
    })
  })
})

// #2438: `--environment-id` defaulted to the string '0', so every
// `custom-domains create -y` without the flag sent environment 0 and the
// server answered "Environment 0 not found" without creating anything.
describe('custom-domains create without --environment-id', () => {
  const environments = [
    { id: 9, name: 'preview/feature', slug: 'preview-feature', is_preview: true },
    { id: 4, name: 'Production', slug: 'production', is_preview: false },
    { id: 5, name: 'Staging', slug: 'staging', is_preview: false },
  ]
  const routes = {
    'GET /projects/7/environments': environments,
    'POST /projects/7/custom-domains': (_url: URL, body: unknown) => ({
      id: 11,
      domain: (body as { domain: string }).domain,
      status: 'pending',
      project_id: 7,
      environment_id: (body as { environment_id: number }).environment_id,
      created_at: '2026-12-03T06:07:15Z',
      updated_at: '2026-12-03T06:07:15Z',
    }),
  }

  test('creates the domain for the production environment, not environment 0', async () => {
    const run = await runWithApi(
      registerCustomDomainsCommands,
      ['custom-domains', 'create', '--project-id', '7', '-d', 'app.example.com', '-y'],
      routes,
    )

    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    const created = run.bodies.find((sent) => sent.request === 'POST /projects/7/custom-domains')
    expect(created?.body).toEqual({ domain: 'app.example.com', environment_id: 4 })
  })

  test('an explicit --environment-id still wins', async () => {
    const run = await runWithApi(
      registerCustomDomainsCommands,
      ['custom-domains', 'create', '--project-id', '7', '-d', 'app.example.com', '--environment-id', '5', '-y'],
      routes,
    )

    expect(run.error).toBeUndefined()
    const created = run.bodies.find((sent) => sent.request === 'POST /projects/7/custom-domains')
    expect(created?.body).toEqual({ domain: 'app.example.com', environment_id: 5 })
    // The environments are not read when the caller named one.
    expect(run.requests).not.toContain('GET /projects/7/environments')
  })

  test('a project with no durable environment is refused before anything is created', async () => {
    const run = await runWithApi(
      registerCustomDomainsCommands,
      ['custom-domains', 'create', '--project-id', '7', '-d', 'app.example.com', '-y'],
      { 'GET /projects/7/environments': [environments[0]] },
    )

    expect(run.requests).not.toContain('POST /projects/7/custom-domains')
    expect(`${run.stdout}${run.stderr}`).toContain('no environment a custom domain can point at')
  })
})

describe('defaultEnvironment', () => {
  test('prefers production, by slug or by name', () => {
    expect(defaultEnvironment([
      { id: 5, name: 'Staging', slug: 'staging', is_preview: false },
      { id: 4, name: 'Production', slug: 'production', is_preview: false },
    ])?.id).toBe(4)
    expect(defaultEnvironment([
      { id: 5, name: 'Staging', slug: 'staging', is_preview: false },
      { id: 6, name: 'production', slug: 'prod-eu', is_preview: false },
    ])?.id).toBe(6)
  })

  test('falls back to the first durable environment, never a preview one', () => {
    expect(defaultEnvironment([
      { id: 9, name: 'preview/x', slug: 'preview-x', is_preview: true },
      { id: 5, name: 'Staging', slug: 'staging', is_preview: false },
    ])?.id).toBe(5)
    expect(defaultEnvironment([
      { id: 9, name: 'preview/x', slug: 'preview-x', is_preview: true },
    ])).toBeUndefined()
    expect(defaultEnvironment([])).toBeUndefined()
  })
})

test('a redirect shows the status the server answers with', () => {
  expect(redirectStatusLabel(307)).toBe('307')
  for (const stored of [null, undefined, 0, 200]) {
    expect(redirectStatusLabel(stored)).toBe('301 (default)')
  }
})
