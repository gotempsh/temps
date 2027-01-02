// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { LOCALES, localeInfo, matchLocale } from './locales'
import {
  LOCALE_STORAGE_KEY,
  initialLocale,
  storeLocale,
  storedLocale,
} from './preference'

afterEach(() => localStorage.removeItem(LOCALE_STORAGE_KEY))

const FINISHED = [
  { tag: 'en' as const },
  { tag: 'es' as const },
  { tag: 'pt-BR' as const },
  { tag: 'zh-CN' as const },
]

test('the language chosen here wins over the browser', () => {
  expect(initialLocale('ru', ['es'], FINISHED)).toBe('ru')
})

test('without a choice, the first finished language of the browser', () => {
  expect(initialLocale(undefined, ['de-AT', 'es-MX', 'en'], FINISHED)).toBe(
    'es'
  )
  expect(initialLocale(undefined, ['ko', 'pl'], FINISHED)).toBe('en')
  expect(initialLocale(undefined, [], FINISHED)).toBe('en')
})

test('a language in preview is never chosen for the reader', () => {
  for (const { tag, complete } of LOCALES)
    expect(initialLocale(undefined, [tag])).toBe(complete ? tag : 'en')
})

test('a browser tag finds the closest language', () => {
  expect(matchLocale('pt-PT')).toBe('pt-BR')
  expect(matchLocale('zh')).toBe('zh-CN')
  expect(matchLocale('zh-Hans-SG')).toBe('zh-CN')
  expect(matchLocale('FR_ca')).toBe('fr')
  expect(matchLocale('ko-KR')).toBeUndefined()
  // Another script: a reader of one may not read the other.
  for (const traditional of ['zh-TW', 'zh-HK', 'zh-Hant', 'zh-Hant-HK'])
    expect(matchLocale(traditional)).toBeUndefined()
})

test('a choice is kept, and one this version does not know is ignored', () => {
  storeLocale('ja')
  expect(storedLocale()).toBe('ja')
  localStorage.setItem(LOCALE_STORAGE_KEY, 'xx')
  expect(storedLocale()).toBeUndefined()
})

test('every language says it is loading, in itself', () => {
  const words = LOCALES.map(({ tag }) => localeInfo(tag).loading)
  expect(new Set(words).size).toBe(LOCALES.length)
})
