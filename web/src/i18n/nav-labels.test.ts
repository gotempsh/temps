// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { settingsNavigationGroups } from '@/components/settings/settings-navigation'
import { setupMenuEntry } from '@/components/dashboard/primary-navigation'
import { PROJECT_NAV_SECTIONS } from '@/lib/project-navigation'
import {
  SERVER_AREAS,
  SERVER_PAGE,
  SETTINGS_AREA_GROUPS,
} from '@/lib/server-navigation'
import { ENGLISH, englishText } from '@/test/text'
import { navLabelFrom } from './nav-labels'
import { createTranslator } from './translator'

interface Entry {
  title: string
  description?: string
  add?: { label: string }
  tabs?: readonly { title: string }[]
}

/** Every word the menus can show from the navigation lists. */
function menuWords(): string[] {
  const words: (string | undefined)[] = [
    SERVER_PAGE.title,
    setupMenuEntry({ visible: true, completedCount: 0, totalCount: 1 })?.title,
    ...PROJECT_NAV_SECTIONS.map((section) => section.title),
  ]
  const add = (entry: Entry) =>
    words.push(
      entry.title,
      entry.description,
      entry.add?.label,
      ...(entry.tabs ?? []).map((tab) => tab.title)
    )
  SERVER_AREAS.forEach(add)
  for (const group of SETTINGS_AREA_GROUPS) {
    words.push(group.label)
    group.areas.forEach(add)
  }
  for (const group of settingsNavigationGroups) {
    words.push(group.label)
    group.items.forEach(add)
  }
  return words.filter((word) => word !== undefined)
}

test('every menu entry has a text to translate', () => {
  const known = new Set(Object.values(ENGLISH.nav))
  const missing = menuWords().filter((word) => !known.has(word))
  expect([...new Set(missing)]).toEqual([])
})

test('two entries never share an English text, which finds them', () => {
  const texts = Object.values(ENGLISH.nav)
  expect(new Set(texts).size).toBe(texts.length)
})

test('a name the lists do not know, such as a plugin, stays as it is', () => {
  const label = navLabelFrom(englishText('nav'))
  expect(label('Example plugin')).toBe('Example plugin')
  expect(label('Projects')).toBe('Projects')
  const spanish = navLabelFrom(
    createTranslator('es', { projects: 'Proyectos' })
  )
  expect(spanish('Projects')).toBe('Proyectos')
})
