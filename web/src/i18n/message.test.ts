// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { createElement, type ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { MessageSyntaxError, parseMessage } from './message'
import { createTranslator } from './translator'
import type { Locale } from './locales'

function say(
  locale: Locale,
  message: string,
  values?: Record<string, string | number>
) {
  return createTranslator(locale, { it: message })('it', values)
}

test('a message fills in its values', () => {
  expect(say('en', 'Visit {name}', { name: 'web' })).toBe('Visit web')
  expect(say('en', 'Port {port}', { port: 8080 })).toBe('Port 8080')
  // One the caller forgot stays visible and the rest still reads.
  expect(say('en', 'Visit {name} now')).toBe('Visit {name} now')
})

test('an apostrophe is an apostrophe, and a backslash writes the syntax', () => {
  expect(say('fr', "l'adresse de {name}", { name: 'web' })).toBe(
    "l'adresse de web"
  )
  expect(say('en', 'Write \\{name\\} and \\<b>')).toBe('Write {name} and <b>')
})

test('a less-than sign that opens no tag is text', () => {
  expect(say('en', '{n} < 5', { n: 3 })).toBe('3 < 5')
})

const RUSSIAN =
  '{n, plural, one {# сервис} few {# сервиса} many {# сервисов} other {# сервиса}}'

test('Russian counts with its own forms', () => {
  const forms = [1, 2, 5, 11, 21, 22, 1.5].map((n) => say('ru', RUSSIAN, { n }))
  expect(forms).toEqual([
    '1 сервис',
    '2 сервиса',
    '5 сервисов',
    '11 сервисов',
    '21 сервис',
    '22 сервиса',
    '1,5 сервиса',
  ])
})

test('Arabic tells six forms apart', () => {
  const message =
    '{n, plural, zero {z} one {o} two {t} few {f} many {m} other {x}}'
  expect(
    [0, 1, 2, 3, 11, 100].map((n) => say('ar', message, { n })).join('')
  ).toBe('zotfmx')
})

test('an exact count wins over its form, and # is written the local way', () => {
  const message = '{n, plural, =0 {none} one {# app} other {# apps}}'
  expect(say('en', message, { n: 0 })).toBe('none')
  expect(say('en', message, { n: 1 })).toBe('1 app')
  expect(say('en', message, { n: 12345 })).toBe('12,345 apps')
  expect(say('de', message, { n: 12345 })).toBe('12.345 apps')
})

test('a choice picks by value and falls back to "other"', () => {
  const message = '{kind, select, db {Database} other {Service}}'
  expect(say('en', message, { kind: 'db' })).toBe('Database')
  expect(say('en', message, { kind: 'toString' })).toBe('Service')
})

test('markup in a sentence is drawn where the translation puts it', () => {
  const values = {
    host: 'example.com',
    link: (inner: ReactNode) => createElement('a', { href: '/' }, inner),
  }
  const html = (locale: Locale, message: string) =>
    renderToStaticMarkup(
      createTranslator(locale, { it: message }).rich('it', values)
    )
  expect(html('en', 'Open <link>{host}</link> first')).toBe(
    'Open <a href="/">example.com</a> first'
  )
  expect(html('ja', '最初に<link>{host}</link>を開く')).toBe(
    '最初に<a href="/">example.com</a>を開く'
  )
})

test('a value is text, never markup', () => {
  const t = createTranslator('en', { it: 'Hi <b>{name}</b>' })
  const html = renderToStaticMarkup(
    t.rich('it', {
      name: '<img src=x onerror=alert(1)>{n, plural, other {x}}',
      b: (inner) => createElement('b', null, inner),
    })
  )
  expect(html).toContain('&lt;img src=x')
  expect(html).not.toContain('<img')
  expect(html).toContain('{n, plural, other {x}}')
})

test('a message that cannot be read says where', () => {
  for (const broken of [
    'Visit {name',
    'Visit }',
    '{n, plural, one {x}}',
    '{n, number}',
    '<b>bold',
    '<b>bold</i>',
    'bold</b>',
    '{n, plural, other {a} other {b}}',
  ])
    expect(() => parseMessage(broken)).toThrow(MessageSyntaxError)
  expect(() => parseMessage('Visit {name')).toThrow('position 11')
})

test('a key from data is only known when the file has it', () => {
  const t = createTranslator('en', { known: 'Known' })
  expect(t.has('known')).toBe(true)
  expect(t.has('constructor')).toBe(false)
})
