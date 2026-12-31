// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  serverNavigationItems,
  settingsPageNavigationItems,
} from '@/lib/command-navigation-catalog'
import { OTHER_AREA, WHATS_NEW_AREAS, areaForEntry, groupByArea } from './areas'

describe('WHATS_NEW_AREAS', () => {
  test('files every scope under one area', () => {
    const scopes = WHATS_NEW_AREAS.flatMap((area) => area.scopes)
    expect(new Set(scopes).size).toBe(scopes.length)
  })

  test('links only to pages the console has, by the name they have there', () => {
    const pages = new Map(
      [...serverNavigationItems, ...settingsPageNavigationItems].map((item) => [
        item.url,
        item.title,
      ])
    )
    for (const area of WHATS_NEW_AREAS) {
      if (!area.href) {
        expect(area.linkLabel).toBeUndefined()
        continue
      }
      expect(pages.has(area.href)).toBe(true)
      expect(area.linkLabel).toBe(pages.get(area.href))
    }
  })

  test('gives every area a unique id and label', () => {
    const areas = [...WHATS_NEW_AREAS, OTHER_AREA]
    expect(new Set(areas.map((area) => area.id)).size).toBe(areas.length)
    expect(new Set(areas.map((area) => area.label)).size).toBe(areas.length)
  })
})

describe('areaForEntry', () => {
  const idOf = (...scopes: string[]) => areaForEntry({ scopes }).id

  test('finds the area a scope is filed under', () => {
    expect(idOf('email')).toBe('email')
    expect(idOf('deployments')).toBe('deployments')
    expect(idOf('postgres-ha')).toBe('databases')
    expect(idOf('auth')).toBe('security')
  })

  test('prefers the part of the product over the console that shows it', () => {
    expect(idOf('otel', 'web')).toBe('observability')
    expect(idOf('web', 'cli')).toBe('cli')
    expect(idOf('web')).toBe('console')
  })

  test('skips a scope it does not know for one it does', () => {
    expect(idOf('unheard-of', 'git')).toBe('git')
  })

  test('files an unscoped or unknown change under everything else', () => {
    expect(areaForEntry({ scopes: [] })).toBe(OTHER_AREA)
    expect(idOf('unheard-of')).toBe('other')
  })
})

describe('groupByArea', () => {
  test('groups in display order, everything else last, entries as written', () => {
    const groups = groupByArea([
      { text: 'unscoped', scopes: [] },
      { text: 'second email', scopes: ['email'] },
      { text: 'a deployment', scopes: ['deployments'] },
      { text: 'first email', scopes: ['email-inbound'] },
    ])
    expect(
      groups.map((group) => [
        group.area.id,
        group.entries.map((entry) => entry.text),
      ])
    ).toEqual([
      ['deployments', ['a deployment']],
      ['email', ['second email', 'first email']],
      ['other', ['unscoped']],
    ])
  })

  test('returns no group for no entries', () => {
    expect(groupByArea([])).toEqual([])
  })
})
