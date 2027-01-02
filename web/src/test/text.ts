// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Area, AreaTranslator, TextKey } from '@/i18n'
import { registerText } from '@/i18n/catalogs'
import { createTranslator, type Catalog } from '@/i18n/translator'
import auth from '@/i18n/locales/en/auth.json'
import nav from '@/i18n/locales/en/nav.json'
import setup from '@/i18n/locales/en/setup.json'
import shell from '@/i18n/locales/en/shell.json'

/** Every English text, for tests. */
export const ENGLISH: Readonly<Record<Area, Catalog>> = {
  auth,
  nav,
  setup,
  shell,
}

/** The English texts of one area, for a function that takes `t`. */
export function englishText<A extends Area>(area: A): AreaTranslator<A> {
  return createTranslator<TextKey<A>>('en', ENGLISH[area])
}

/** Load every English text, as a browser has once a page is on screen. */
export function registerEnglish(): void {
  for (const [area, catalog] of Object.entries(ENGLISH))
    registerText('en', area as Area, catalog)
}
