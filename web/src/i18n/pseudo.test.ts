// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { ENGLISH } from '@/test/text'
import { parseMessage } from './message'
import { pseudoCatalog, pseudoText } from './pseudo'
import { createTranslator } from './translator'

test('the development language changes words and keeps the message working', () => {
  const text = pseudoText(
    '{n, plural, one {# app} other {# apps}} in <b>{name}</b>'
  )
  const t = createTranslator('en', { it: text })
  expect(t('it', { n: 1, name: 'web' })).toStartWith('[1 ápp íñ web')
  expect(t('it', { n: 2, name: 'web' })).toStartWith('[2 áppš')
})

test('every English text is still a message in it', () => {
  for (const catalog of Object.values(ENGLISH))
    for (const text of Object.values(pseudoCatalog(catalog)))
      expect(() => parseMessage(text)).not.toThrow()
})
