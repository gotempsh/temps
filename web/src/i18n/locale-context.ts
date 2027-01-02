// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { createContext } from 'react'
import { loadText, type Area } from './catalogs'
import { SOURCE_LOCALE, type Locale } from './locales'
import { initialLocale } from './preference'

export interface LocaleContextValue {
  locale: Locale
  /**
   * Change the language. Resolves once its texts are here and the switch has
   * started; rejects, changing nothing, when they cannot be downloaded.
   */
  setLocale: (locale: Locale) => Promise<void>
}

/**
 * English outside a provider, so a component rendered on its own (a test, a
 * screen a downstream edition mounts) still has its texts.
 */
export const LocaleContext = createContext<LocaleContextValue>({
  locale: SOURCE_LOCALE,
  setLocale: () =>
    Promise.reject(new Error('The language needs a LocaleProvider to change')),
})

let active: Locale | undefined

/** The language in use, for code that is not a component. */
export function activeLocale(): Locale {
  active ??= initialLocale()
  return active
}

export function setActiveLocale(locale: Locale | undefined) {
  active = locale
}

/**
 * Start downloading a page's texts with its code, so showing the page does
 * not wait for one and then the other.
 */
export function preloadText(...areas: Area[]): void {
  for (const area of areas) loadText(activeLocale(), area)
}

/** `lazy(() => withText(import('./pages/Setup'), 'setup'))` */
export function withText<T>(page: Promise<T>, ...areas: Area[]): Promise<T> {
  preloadText(...areas)
  return page
}
