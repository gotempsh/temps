// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { createHash } from 'node:crypto'
import { existsSync, readFileSync, readdirSync, writeFileSync } from 'node:fs'
import path from 'node:path'
import { gzipSync } from 'node:zlib'
import glossary from '../../src/i18n/glossary.json'
import { LOCALES, SOURCE_LOCALE, type Locale } from '../../src/i18n/locales'
import { hasOwn, parseMessage, type Message } from '../../src/i18n/message'

/** Checks on the text files themselves: `web/src/i18n/locales/<tag>/<area>.json`. */

export type Texts = Record<string, string>

export const LOCALES_DIR = path.resolve(
  import.meta.dirname,
  '../../src/i18n/locales'
)
/** What each English text was when its translations were last confirmed. */
export const CONFIRMED_DIR = path.join(import.meta.dirname, 'confirmed')

/** A page waits for its area's file, so a larger area has to be split. */
export const MAX_GZIP_BYTES = 25 * 1024

const readTexts = (file: string): Texts =>
  JSON.parse(readFileSync(file, 'utf8')) as Texts

export const textFile = (locale: string, area: string) =>
  path.join(LOCALES_DIR, locale, `${area}.json`)

export function areas(): string[] {
  return readdirSync(path.join(LOCALES_DIR, SOURCE_LOCALE))
    .filter((name) => name.endsWith('.json'))
    .map((name) => name.slice(0, -'.json'.length))
    .sort()
}

/** What a message needs from its caller, and the plural forms it writes. */
export interface Shape {
  /** Names of the values it is given, a plural's count included. */
  values: Set<string>
  tags: Set<string>
  /** `name:case,case` for each select. */
  selects: Set<string>
  /** The forms of each plural, without exact ones such as `=0`. */
  plurals: string[][]
}

export function shapeOf(message: Message, shape?: Shape): Shape {
  const out = shape ?? {
    values: new Set(),
    tags: new Set(),
    selects: new Set(),
    plurals: [],
  }
  for (const node of message) {
    if (typeof node === 'string' || node.type === 'number') continue
    if (node.type === 'tag') {
      out.tags.add(node.name)
      shapeOf(node.children, out)
      continue
    }
    out.values.add(node.name)
    if (node.type === 'value') continue
    const cases = Object.keys(node.cases)
    if (node.type === 'plural')
      out.plurals.push(cases.filter((label) => !label.startsWith('=')))
    else out.selects.add(`${node.name}:${cases.sort().join(',')}`)
    Object.values(node.cases).forEach((inner) => shapeOf(inner, out))
  }
  return out
}

const sameSet = (a: Set<string>, b: Set<string>) =>
  a.size === b.size && [...a].every((item) => b.has(item))

const show = (set: Set<string>) => [...set].sort().join(', ') || 'none'

const count = (text: string, part: string) => text.split(part).length - 1

/** `part` as a word of its own: "Git" is not in "GitHub", but is in "Git-Anbieter". */
const countWord = (text: string, part: string) =>
  text.match(
    new RegExp(
      `(?<![A-Za-z0-9])${part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(?![A-Za-z0-9])`,
      'g'
    )
  )?.length ?? 0

/** A sentence, which no language writes as English does. */
const SENTENCE = /(?:[a-z]{2,}\s+){3}[a-z]{2,}/i

/** What is wrong with one translated text, given the English it says. */
export function messageProblems(
  locale: Locale,
  english: string,
  text: string
): string[] {
  let source: Shape
  let shape: Shape
  try {
    source = shapeOf(parseMessage(english))
    shape = shapeOf(parseMessage(text))
  } catch (error) {
    return [(error as Error).message]
  }
  const problems: string[] = []
  if (!sameSet(source.values, shape.values))
    problems.push(
      `has the values ${show(shape.values)}; the English has ${show(source.values)}`
    )
  if (!sameSet(source.tags, shape.tags))
    problems.push(
      `has the tags ${show(shape.tags)}; the English has ${show(source.tags)}`
    )
  if (!sameSet(source.selects, shape.selects))
    problems.push('does not have the choices the English has')
  const forms = new Intl.PluralRules(locale)
    .resolvedOptions()
    .pluralCategories.slice()
    .sort()
  for (const plural of shape.plurals)
    if (plural.slice().sort().join() !== forms.join())
      problems.push(
        `has the plural forms ${plural.join(', ')}; ${locale} needs ${forms.join(', ')}`
      )
  if (locale === SOURCE_LOCALE) return problems
  if (!text.trim()) problems.push('is empty')
  if (text === english && SENTENCE.test(english))
    problems.push('is still in English')
  for (const code of new Set(english.match(/`[^`]+`/g)))
    if (count(text, code) !== count(english, code))
      problems.push(`must keep ${code} as it is`)
  for (const name of glossary.keep)
    if (
      countWord(english, name) > 0 &&
      countWord(text, name) === 0 &&
      // German joins names: "Temps-Cloud-Konto".
      countWord(text.replace(/-/g, ' '), name) === 0
    )
      problems.push(`must keep the name "${name}"`)
  return problems
}

/** Missing, unknown and wrong texts of one language's file. */
export function areaProblems(
  locale: Locale,
  english: Texts,
  texts: Texts
): string[] {
  const problems: string[] = []
  for (const key of Object.keys(english)) {
    if (!hasOwn(texts, key)) problems.push(`${key}: missing`)
    else
      for (const problem of messageProblems(locale, english[key], texts[key]))
        problems.push(`${key}: ${problem}`)
  }
  for (const key of Object.keys(texts))
    if (!hasOwn(english, key)) problems.push(`${key}: not in the English file`)
  return problems
}

export function catalogProblems(): string[] {
  const problems: string[] = []
  const all = areas()
  for (const area of all) {
    const english = readTexts(textFile(SOURCE_LOCALE, area))
    for (const { tag } of LOCALES) {
      const where = `${tag}/${area}.json`
      const file = textFile(tag, area)
      if (!existsSync(file)) {
        problems.push(`${where}: missing file`)
        continue
      }
      const size = gzipSync(readFileSync(file)).length
      if (size > MAX_GZIP_BYTES)
        problems.push(
          `${where}: ${Math.ceil(size / 1024)} KB gzipped, over ${MAX_GZIP_BYTES / 1024} KB; split the area`
        )
      for (const problem of areaProblems(tag, english, readTexts(file)))
        problems.push(`${where}: ${problem}`)
    }
  }
  const known = new Set<string>(LOCALES.map((locale) => locale.tag))
  for (const entry of readdirSync(LOCALES_DIR, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue
    if (!known.has(entry.name))
      problems.push(`${entry.name}/: not a language in locales.ts`)
    for (const name of readdirSync(path.join(LOCALES_DIR, entry.name)))
      if (!all.includes(name.replace(/\.json$/, '')))
        problems.push(`${entry.name}/${name}: not an English file`)
  }
  return problems
}

// ── English that changed after it was translated ────────────────────────────

const fingerprint = (text: string) =>
  createHash('sha256').update(text).digest('hex').slice(0, 8)

const confirmedFile = (area: string) => path.join(CONFIRMED_DIR, `${area}.json`)

const readConfirmed = (area: string): Texts =>
  existsSync(confirmedFile(area)) ? readTexts(confirmedFile(area)) : {}

export interface Drift {
  /** English texts whose translations nobody has confirmed. */
  added: string[]
  /** English texts that changed since their translations were confirmed. */
  changed: string[]
  /** Confirmed texts that no longer exist. */
  removed: string[]
}

export function driftOf(english: Texts, confirmed: Texts): Drift {
  const keys = Object.keys(english)
  return {
    added: keys.filter((key) => !hasOwn(confirmed, key)),
    changed: keys.filter(
      (key) =>
        hasOwn(confirmed, key) && confirmed[key] !== fingerprint(english[key])
    ),
    removed: Object.keys(confirmed).filter((key) => !hasOwn(english, key)),
  }
}

export function driftProblems(): string[] {
  return areas().flatMap((area) => {
    const drift = driftOf(
      readTexts(textFile(SOURCE_LOCALE, area)),
      readConfirmed(area)
    )
    return [
      ...drift.changed.map(
        (key) =>
          `${area}: ${key}: the English changed. Update its translations, then run \`bun run i18n:accept ${area}:${key}\``
      ),
      ...[...drift.added, ...drift.removed].map(
        (key) => `${area}: ${key}: run \`bun run i18n:accept\``
      ),
    ]
  })
}

/**
 * Record the English texts as translated. New and removed ones need nothing
 * more; a changed one only when it is named, so that nobody confirms
 * translations of a text they did not look at.
 */
export function confirm(named: readonly string[]): string[] {
  const left: string[] = []
  for (const area of areas()) {
    const english = readTexts(textFile(SOURCE_LOCALE, area))
    const confirmed = readConfirmed(area)
    const { changed } = driftOf(english, confirmed)
    const waiting = new Set(
      changed.filter((key) => !named.includes(`${area}:${key}`))
    )
    left.push(...[...waiting].map((key) => `${area}:${key}`))
    const next = Object.fromEntries(
      Object.keys(english)
        .sort()
        .map((key) => [
          key,
          waiting.has(key) ? confirmed[key] : fingerprint(english[key]),
        ])
    )
    writeFileSync(confirmedFile(area), `${JSON.stringify(next, null, 2)}\n`)
  }
  return left
}

export function readEnglish(): Record<string, Texts> {
  return Object.fromEntries(
    areas().map((area) => [area, readTexts(textFile(SOURCE_LOCALE, area))])
  )
}
