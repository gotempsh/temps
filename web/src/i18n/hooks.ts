// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useContext } from 'react'
import {
  textForPage,
  translatorOf,
  type Area,
  type AreaTranslator,
} from './catalogs'
import { formattersFor, type Formatters } from './format'
import { LocaleContext, type LocaleContextValue } from './locale-context'

/** The language in use, and how to change it. */
export function useLocale(): LocaleContextValue {
  return useContext(LocaleContext)
}

/**
 * The texts of one area: `const t = useText('auth')`, then `t('login.title')`.
 *
 * The first component to need an area waits for it behind the page's own
 * skeleton (`Suspense`). Never use it in a skeleton or another fallback.
 */
export function useText<A extends Area>(area: A): AreaTranslator<A> {
  const { locale } = useLocale()
  const entry = textForPage(locale, area)
  // Thrown for `Suspense` to wait on, rather than read with `use`: inside a
  // test's `act`, React takes any `use` for a page still waiting and drops the
  // updates queued after it, even when the texts are already here.
  if (entry.failed) throw entry.failed.error
  if (!entry.ready) throw entry.promise
  return translatorOf(entry.ready)
}

/** Dates and numbers the way the chosen language writes them. */
export function useFormat(): Formatters {
  return formattersFor(useLocale().locale)
}
