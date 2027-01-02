// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  startTransition,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { loadText, loadedAreas } from './catalogs'
import { LocaleContext, activeLocale, setActiveLocale } from './locale-context'
import type { Locale } from './locales'
import { LOCALE_STORAGE_KEY, storeLocale, storedLocale } from './preference'

/**
 * The language of everything below it.
 *
 * Its value changes only with the language, so a page that loads more texts
 * re-renders nothing else.
 */
export function LocaleProvider({ children }: { children: ReactNode }) {
  const [locale, setShown] = useState<Locale>(activeLocale)
  const latest = useRef(0)

  const change = useCallback(async (next: Locale) => {
    latest.current += 1
    const request = latest.current
    // Everything on screen is loaded in the new language first, so the page
    // neither blanks nor shows two languages.
    await Promise.all(
      loadedAreas(activeLocale()).map((area) => loadText(next, area).promise)
    )
    // A later choice wins, whichever finishes downloading first.
    if (request !== latest.current) return false
    setActiveLocale(next)
    startTransition(() => setShown(next))
    return true
  }, [])

  const setLocale = useCallback(
    async (next: Locale) => {
      if (await change(next)) storeLocale(next)
    },
    [change]
  )

  // A screen reader picks its voice, and the browser its Chinese or Japanese
  // glyphs and its capital letters (Turkish i), from the document's language.
  useEffect(() => {
    document.documentElement.lang = locale
  }, [locale])

  // Chosen in another tab: this one follows.
  useEffect(() => {
    const onStorage = (event: StorageEvent) => {
      if (event.key !== LOCALE_STORAGE_KEY) return
      const chosen = storedLocale()
      if (chosen && chosen !== activeLocale())
        // It stays in its language if the files cannot be downloaded.
        change(chosen).catch(() => undefined)
    }
    window.addEventListener('storage', onStorage)
    return () => window.removeEventListener('storage', onStorage)
  }, [change])

  const value = useMemo(() => ({ locale, setLocale }), [locale, setLocale])
  return (
    <LocaleContext.Provider value={value}>{children}</LocaleContext.Provider>
  )
}
