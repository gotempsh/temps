// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type {
  DsnForwardingResponse,
  ErrorIssueTemplateResponse,
  PerformanceThresholdsResponse,
} from '@/api/client/types.gen'
import {
  autoResolveBody,
  autoResolveFormSchema,
  describeForwarding,
  errorTime,
  forwardingCounts,
  formatQuietPeriod,
  forwardingFormSchema,
  issueTemplateBody,
  issueTemplateFormSchema,
  issueTemplateFormValues,
  parseLabels,
  thresholdsFormSchema,
} from './automation-settings'

describe('auto-resolve', () => {
  const schema = autoResolveFormSchema(1, 720)

  test('off ignores the hours and sends null', () => {
    const value = schema.parse({ enabled: false, after_hours: Number.NaN })
    expect(autoResolveBody(value)).toBeNull()
  })

  test('on needs whole hours within the server limits', () => {
    expect(
      autoResolveBody(schema.parse({ enabled: true, after_hours: 24 }))
    ).toBe(24)
    expect(schema.safeParse({ enabled: true, after_hours: 0 }).success).toBe(
      false
    )
    expect(schema.safeParse({ enabled: true, after_hours: 721 }).success).toBe(
      false
    )
    expect(schema.safeParse({ enabled: true, after_hours: 1.5 }).success).toBe(
      false
    )
  })

  test('quiet periods read in days when they are whole days', () => {
    expect(formatQuietPeriod(1)).toBe('1 hour')
    expect(formatQuietPeriod(36)).toBe('36 hours')
    expect(formatQuietPeriod(24)).toBe('1 day')
    expect(formatQuietPeriod(720)).toBe('30 days')
  })
})

describe('issue template', () => {
  const limits: ErrorIssueTemplateResponse = {
    title_prefix: null,
    labels: [],
    body_footer: null,
    max_title_prefix_chars: 10,
    max_labels: 2,
    max_label_chars: 5,
    max_body_footer_chars: 20,
  }
  const schema = issueTemplateFormSchema(limits)

  test('labels are one comma-separated line, trimmed and de-duplicated', () => {
    expect(parseLabels(' bug, , triage ,bug')).toEqual(['bug', 'triage'])
  })

  test('empty fields clear the template', () => {
    const value = schema.parse(issueTemplateFormValues(limits))
    expect(issueTemplateBody(value)).toEqual({
      title_prefix: null,
      labels: [],
      body_footer: null,
    })
  })

  test('the server limits are checked before saving', () => {
    expect(
      schema.safeParse({ title_prefix: '', labels: 'a, b, c', body_footer: '' })
        .success
    ).toBe(false)
    expect(
      schema.safeParse({ title_prefix: '', labels: 'toolong', body_footer: '' })
        .success
    ).toBe(false)
    expect(
      schema.safeParse({
        title_prefix: '[a-very-long]',
        labels: '',
        body_footer: '',
      }).success
    ).toBe(false)
  })

  test('saved values round-trip through the form', () => {
    const saved = {
      ...limits,
      title_prefix: '[err]',
      labels: ['bug', 'p1'],
      body_footer: 'cc ops',
    }
    expect(
      issueTemplateBody(schema.parse(issueTemplateFormValues(saved)))
    ).toEqual({
      title_prefix: '[err]',
      labels: ['bug', 'p1'],
      body_footer: 'cc ops',
    })
  })
})

describe('N+1 thresholds', () => {
  const limits: PerformanceThresholdsResponse = {
    n_plus_one_min_repeats: 5,
    n_plus_one_min_total_ms: 50,
    default_min_repeats: 5,
    default_min_total_ms: 50,
    min_repeats: 2,
    max_repeats: 1000,
    max_total_ms: 60_000,
  }
  const schema = thresholdsFormSchema(limits)

  test('values inside the server range pass', () => {
    expect(
      schema.safeParse({
        n_plus_one_min_repeats: 2,
        n_plus_one_min_total_ms: 0,
      }).success
    ).toBe(true)
  })

  test('values outside it are refused', () => {
    expect(
      schema.safeParse({
        n_plus_one_min_repeats: 1,
        n_plus_one_min_total_ms: 0,
      }).success
    ).toBe(false)
    expect(
      schema.safeParse({
        n_plus_one_min_repeats: 5,
        n_plus_one_min_total_ms: 60_001,
      }).success
    ).toBe(false)
  })
})

describe('DSN forwarding', () => {
  test('an empty DSN stops forwarding, a malformed one is refused', () => {
    expect(forwardingFormSchema.safeParse({ forward_dsn: '' }).success).toBe(
      true
    )
    expect(
      forwardingFormSchema.safeParse({
        forward_dsn: 'https://abc123@errors.example.test/42',
      }).success
    ).toBe(true)
    expect(
      forwardingFormSchema.safeParse({ forward_dsn: 'errors.example.test/42' })
        .success
    ).toBe(false)
  })

  const base: DsnForwardingResponse = {
    dsn_id: 1,
    enabled: true,
    target: 'https://***@errors.example.test/42',
    target_host: 'errors.example.test',
    forwarded: 0,
    failed: 0,
    dropped: 0,
    last_success_at: null,
    last_error: null,
    last_error_at: null,
    stats_since: '2026-12-01T00:00:00Z',
    replay_forwarded: true,
  }

  test('the status says whether events reach the other tracker', () => {
    expect(describeForwarding({ ...base, enabled: false }).tone).toBe('off')
    expect(describeForwarding(base).tone).toBe('pending')
    expect(
      describeForwarding({
        ...base,
        forwarded: 3,
        last_success_at: '2026-12-06T10:00:00Z',
      })
    ).toEqual({ tone: 'ok', text: 'Forwarding to errors.example.test: 3 sent' })
  })

  test('an error newer than the last success is shown, an older one is not', () => {
    const failing = describeForwarding({
      ...base,
      last_success_at: '2026-12-06T10:00:00Z',
      last_error: 'HTTP 403',
      last_error_at: '2026-12-06T11:00:00Z',
    })
    expect(failing.tone).toBe('error')
    expect(failing.text).toContain('HTTP 403')
    expect(
      describeForwarding({
        ...base,
        last_success_at: '2026-12-06T12:00:00Z',
        last_error: 'HTTP 403',
        last_error_at: '2026-12-06T11:00:00Z',
      }).tone
    ).toBe('ok')
  })
})

describe('forwarding facts', () => {
  test('counts read as one line', () => {
    expect(forwardingCounts({ forwarded: 1204, failed: 3, dropped: 0 })).toBe(
      '1,204 forwarded · 3 failed · 0 dropped'
    )
  })

  test('an error today shows its time, an older one its date', () => {
    const now = new Date('2026-12-07T15:00:00')
    expect(errorTime('2026-12-07T14:02:00', now)).toMatch(/14:02|2:02/)
    expect(errorTime('2026-12-01T14:02:00', now)).toMatch(/Dec|12/)
  })
})
