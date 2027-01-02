// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The languages the console is written in.
 *
 * To add one: add it here, then add a file for every area under
 * `locales/<tag>/`. `bun run i18n:check` lists what is missing.
 */
export const LOCALES = [
  { tag: 'en', name: 'English', complete: true, loading: 'Loading…' },
  { tag: 'zh-CN', name: '简体中文', complete: false, loading: '正在加载…' },
  { tag: 'es', name: 'Español', complete: false, loading: 'Cargando…' },
  { tag: 'fr', name: 'Français', complete: false, loading: 'Chargement…' },
  { tag: 'de', name: 'Deutsch', complete: false, loading: 'Wird geladen…' },
  {
    tag: 'pt-BR',
    name: 'Português (Brasil)',
    complete: false,
    loading: 'Carregando…',
  },
  { tag: 'ru', name: 'Русский', complete: false, loading: 'Загрузка…' },
  { tag: 'tr', name: 'Türkçe', complete: false, loading: 'Yükleniyor…' },
  { tag: 'ja', name: '日本語', complete: false, loading: '読み込み中…' },
  // Its words are translated; the layout is still left to right.
  { tag: 'ar', name: 'العربية', complete: false, loading: 'جارٍ التحميل…' },
] as const satisfies readonly LocaleInfo[]

interface LocaleInfo {
  /** BCP 47 tag, also the folder name under `locales/`. */
  tag: string
  /** The language's name in itself: the reader may not know the current one. */
  name: string
  /**
   * The whole console is translated and a native speaker has reviewed it.
   * Until then the menu says "Preview" and a browser never selects it.
   */
  complete: boolean
  /**
   * Announced while the console loads. It is here and not in an area's file
   * because a loading screen cannot wait for a download of its own.
   */
  loading: string
}

export type Locale = (typeof LOCALES)[number]['tag']

export const SOURCE_LOCALE: Locale = 'en'

export function isLocale(value: unknown): value is Locale {
  return LOCALES.some((locale) => locale.tag === value)
}

export function localeInfo(tag: Locale): LocaleInfo {
  return LOCALES.find((locale) => locale.tag === tag) ?? LOCALES[0]
}

/**
 * The supported language closest to a browser's tag: the same tag, else one
 * of the same language (`pt-PT` reads `pt-BR`). Traditional Chinese is not
 * matched to Simplified: they are different scripts.
 */
export function matchLocale(
  tag: string,
  candidates: readonly { tag: Locale }[] = LOCALES
): Locale | undefined {
  const wanted = tag.trim().toLowerCase().replace(/_/g, '-')
  if (/^zh-(hant|tw|hk|mo)\b/.test(wanted)) return undefined
  const exact = candidates.find((c) => c.tag.toLowerCase() === wanted)
  if (exact) return exact.tag
  const language = wanted.split('-')[0]
  return candidates.find((c) => c.tag.split('-')[0] === language)?.tag
}
