// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMemo } from 'react'
import type { AreaTranslator } from './catalogs'
import { useText } from './hooks'
import source from './locales/en/nav.json'

/**
 * Names of pages and menu entries.
 *
 * The navigation lists (`lib/server-navigation.ts`, `lib/project-navigation.ts`,
 * `settings-navigation.ts`) are written in English: search, the command
 * palette and their own tests read them. What a menu shows is looked up here
 * by that English text. A test checks that every entry has one.
 */
const keyByLabel = new Map(
  Object.entries(source).map(([key, label]) => [label, key])
)

export type NavLabel = (english: string) => string

/** The same lookup for code that is not a component. */
export function navLabelFrom(t: AreaTranslator<'nav'>): NavLabel {
  return (english) => {
    const key = keyByLabel.get(english)
    return key !== undefined && t.has(key) ? t(key) : english
  }
}

/** `label(item.title)`. A name it does not know (a plugin's) stays as it is. */
export function useNavLabel(): NavLabel {
  const t = useText('nav')
  return useMemo(() => navLabelFrom(t), [t])
}
