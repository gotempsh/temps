// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  LOCALES,
  SOURCE_LOCALE,
  isLocale,
  matchLocale,
  type Locale,
} from './locales'

export const LOCALE_STORAGE_KEY = 'temps.locale'

/** What this browser last chose, or `undefined` when it never did. */
export function storedLocale(): Locale | undefined {
  try {
    const stored = globalThis.localStorage?.getItem(LOCALE_STORAGE_KEY)
    return isLocale(stored) ? stored : undefined
  } catch {
    // Storage is refused in some private modes: the choice lasts the visit.
    return undefined
  }
}

export function storeLocale(locale: Locale): void {
  try {
    globalThis.localStorage?.setItem(LOCALE_STORAGE_KEY, locale)
  } catch {
    // See `storedLocale`.
  }
}

/**
 * The language to open in: the one chosen here, else the browser's first
 * language the console is completely translated to, else English. One still
 * in preview is only ever the reader's own choice.
 */
export function initialLocale(
  stored: Locale | undefined = storedLocale(),
  browser: readonly string[] = globalThis.navigator?.languages ?? [],
  complete: readonly { tag: Locale }[] = LOCALES.filter((l) => l.complete)
): Locale {
  if (stored) return stored
  for (const tag of browser) {
    const match = matchLocale(tag, complete)
    if (match) return match
  }
  return SOURCE_LOCALE
}
