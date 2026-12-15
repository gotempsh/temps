// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import { buildCustomDomainUpdateBody, customDomainTimestamp, redirectStatusLabel } from './index.js'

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

test('a redirect shows the status the server answers with', () => {
  expect(redirectStatusLabel(307)).toBe('307')
  for (const stored of [null, undefined, 0, 200]) {
    expect(redirectStatusLabel(stored)).toBe('301 (default)')
  }
})
