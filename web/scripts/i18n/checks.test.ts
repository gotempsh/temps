// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  areaProblems,
  catalogProblems,
  driftOf,
  driftProblems,
  messageProblems,
  readEnglish,
} from './catalogs'
import {
  baselineProblems,
  callProblems,
  parseSource,
  readBaseline,
  scanConsole,
  scanFile,
} from './source'

// ── The console as it is ────────────────────────────────────────────────────
// Something listed here is fixed as `web/AGENTS.md` ("Text and languages")
// says; `bun run i18n:check` prints the same list.

test('every text is in every language', () => {
  expect(catalogProblems()).toEqual([])
})

test('no English text changed without its translations', () => {
  expect(driftProblems()).toEqual([])
})

test('the code adds no text of its own and asks for texts correctly', () => {
  const scan = scanConsole(readEnglish())
  expect(scan.calls).toEqual([])
  expect(scan.unused).toEqual([])
  expect(baselineProblems(scan.counts, readBaseline())).toEqual([])
}, 60_000)

// ── What the checks notice ──────────────────────────────────────────────────

test('a translation keeps the values, tags and names of the English', () => {
  const english = 'Open <b>{name}</b> in Temps Cloud'
  expect(
    messageProblems('es', english, 'Abre <b>{name}</b> en Temps Cloud')
  ).toEqual([])
  expect(messageProblems('es', english, 'Abre <b>{nombre}</b>')).toHaveLength(3)
  expect(messageProblems('es', english, 'Abre {name}')).toHaveLength(3)
  expect(messageProblems('es', 'Run `docker ps`', 'Ejecuta docker')).toEqual([
    'must keep `docker ps` as it is',
  ])
  // A name joined to a word, as German does.
  expect(
    messageProblems('de', 'Your Temps Cloud account', 'Ihr Temps-Cloud-Konto')
  ).toEqual([])
})

test('a translation has exactly the plural forms of its language', () => {
  const english = '{n, plural, one {# app} other {# apps}}'
  expect(messageProblems('en', english, english)).toEqual([])
  expect(messageProblems('ja', english, '{n, plural, other {# 個}}')).toEqual(
    []
  )
  const [problem] = messageProblems(
    'ru',
    english,
    '{n, plural, one {#} other {#}}'
  )
  expect(problem).toContain('ru needs few, many, one, other')
})

test('a sentence left in English is noticed; a shared word is not', () => {
  const sentence = 'Could not load the page'
  expect(messageProblems('fr', sentence, sentence)).toEqual([
    'is still in English',
  ])
  expect(messageProblems('fr', 'Service', 'Service')).toEqual([])
})

test('missing and unknown texts are named', () => {
  expect(
    areaProblems('es', { a: 'One', b: 'Two' }, { a: 'Uno', c: 'X' })
  ).toEqual(['b: missing', 'c: not in the English file'])
})

test('a changed English text waits for its translations', () => {
  const confirmed = { kept: 'c2f4d3a1', gone: 'ffffffff', edited: '00000000' }
  const drift = driftOf({ edited: 'New words', fresh: 'Fresh' }, confirmed)
  expect(drift).toEqual({
    added: ['fresh'],
    changed: ['edited'],
    removed: ['kept', 'gone'],
  })
})

function found(code: string) {
  return scanFile(parseSource('page.tsx', code))
}

test('text written in the code is found wherever a person reads it', () => {
  const { text } = found(`
    const columns = [{ title: 'Status', id: 'status' }]
    toast.error('Could not save the domain')
    export const Page = ({ ok, n }) => (
      <div className="flex items-center" title="More actions">
        Domains {ok ? 'Done' : \`Failed \${n} times\`}
      </div>
    )`)
  expect(text.map((f) => f.text)).toEqual([
    'Status',
    'Could not save the domain',
    'More actions',
    'Domains',
    'Done',
    'Failed times',
  ])
})

test('code, names and examples are not text', () => {
  const { text } = found(`
    import { x } from 'Some Module'
    console.error('Could not read the file')
    if (error.title === 'Authentication Required') throw new Error('Not found here')
    // i18n-ignore: an HTTP status line is the same in every language
    const line = { label: 'Not Found' }
    export const Page = () => (
      <div className="Large Title" data-x="Some words">
        GitHub <input placeholder="you@example.com" /> 42%
      </div>
    )`)
  expect(text).toEqual([])
})

test('dates and numbers written by the browser are counted', () => {
  const { format } = found(`
    const a = value.toLocaleString()
    const b = new Intl.NumberFormat('en').format(value)`)
  expect(format).toHaveLength(2)
  const counts = { text: {}, format: { pages: 2 } }
  expect(baselineProblems(counts, { text: {}, format: { pages: 2 } })).toEqual(
    []
  )
  expect(
    baselineProblems(counts, { text: {}, format: { pages: 1 } })[0]
  ).toContain('src/pages: 2')
})

test('a call gives a message the values it needs', () => {
  const english = { auth: { hi: 'Hi {name}', link: 'Read <a>this</a>' } }
  const problems = callProblems(
    parseSource(
      'page.tsx',
      `const t = useText('auth')
       t('hi', { name })
       t('hi')
       t('hi', { name, age: 1 })
       t('link', { a })
       t.rich('link', { a })`
    ),
    english
  )
  expect(problems).toEqual([
    'page.tsx:2: "hi" needs name',
    'page.tsx:3: "hi" does not use age',
    'page.tsx: "link" has tags: use t.rich',
  ])
})
