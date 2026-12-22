// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { rebaseDraft, supersedes } from './server-draft'

describe('rebaseDraft', () => {
  test('an untouched field follows the new copy and an edited one stays', () => {
    const reference = { cpu: '1', memory: '512' }
    const draft = { cpu: '2', memory: '512' }
    const fresh = { cpu: '1', memory: '1024' }
    expect(rebaseDraft(draft, reference, fresh)).toEqual({
      cpu: '2',
      memory: '1024',
    })
  })

  test('nested fields rebase one by one, so an edited limit keeps a new list', () => {
    const limits = (minute: number, blocked: string[]) => ({
      rateLimiting: {
        state: 'on',
        minute,
        whitelistIps: [],
        blacklistIps: blocked,
      },
    })
    // The minute limit was edited; another operator blocked an address.
    expect(
      rebaseDraft(limits(3, []), limits(10, []), limits(10, ['198.51.100.7']))
    ).toEqual(limits(3, ['198.51.100.7']))
  })

  test('a list is one field: an edited list keeps the edit whole', () => {
    expect(
      rebaseDraft(
        { ips: ['192.0.2.1', '192.0.2.2'] },
        { ips: ['192.0.2.1'] },
        { ips: ['198.51.100.7'] }
      )
    ).toEqual({ ips: ['192.0.2.1', '192.0.2.2'] })
  })

  test('a field undone back to the reference takes the new copy', () => {
    // What was sent is the reference after a save: an edit made while it was
    // on its way, even back to the old value, stays.
    expect(rebaseDraft({ on: false }, { on: true }, { on: true })).toEqual({
      on: false,
    })
    expect(rebaseDraft({ on: true }, { on: true }, { on: false })).toEqual({
      on: false,
    })
  })
  test('every kind of blank is the same untouched field', () => {
    // An emptied number input holds NaN; the server leaves the field out.
    expect(
      rebaseDraft({ minute: NaN }, { minute: undefined }, { minute: 20 })
    ).toEqual({ minute: 20 })
    expect(rebaseDraft({ name: '' }, { name: null }, { name: 'web' })).toEqual({
      name: 'web',
    })
    // A value is still an edit over a blank.
    expect(rebaseDraft({ minute: 5 }, { minute: NaN }, { minute: 20 })).toEqual(
      {
        minute: 5,
      }
    )
  })
  test('a key removed while a save is on its way stays removed', () => {
    // Labels as sent; one removed before the answer came back.
    type Labels = { target_labels: Record<string, string> }
    const sent: Labels = { target_labels: { region: 'eu', tier: 'web' } }
    const draft: Labels = { target_labels: { tier: 'web' } }
    const rebased = rebaseDraft(draft, sent, sent)
    expect(rebased).toEqual({ target_labels: { tier: 'web' } })
    expect(Object.keys(rebased.target_labels)).toEqual(['tier'])
    // Gone from the new copy and untouched here: gone too.
    const fresh = rebaseDraft(sent, sent, { target_labels: { tier: 'web' } })
    expect(Object.keys(fresh.target_labels)).toEqual(['tier'])
  })
})

describe('supersedes', () => {
  const copy = (updatedAt: string, id = 1) => ({ id, updated_at: updatedAt })
  const saved = copy('2026-01-01T00:00:02Z')

  test('a copy read before a save finished does not replace its answer', () => {
    expect(supersedes(copy('2026-01-01T00:00:01Z'), saved)).toBe(false)
    expect(supersedes(copy('2026-01-01T00:00:02Z'), saved)).toBe(true)
    expect(supersedes(copy('2026-01-01T00:00:03Z'), saved)).toBe(true)
  })

  test('copies are ordered below the millisecond', () => {
    const within = copy('2026-01-01T00:00:02.123456Z')
    expect(supersedes(copy('2026-01-01T00:00:02.123999Z'), within)).toBe(true)
    expect(supersedes(copy('2026-01-01T00:00:02.1234Z'), within)).toBe(false)
  })

  test('another record, or a time that cannot be read, replaces it', () => {
    expect(supersedes(copy('2026-01-01T00:00:01Z', 2), saved)).toBe(true)
    expect(supersedes({ id: 1 }, saved)).toBe(true)
    expect(supersedes(saved, { id: 1 })).toBe(true)
  })
})
