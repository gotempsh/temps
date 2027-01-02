// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type auth from './locales/en/auth.json'
import type nav from './locales/en/nav.json'
import type setup from './locales/en/setup.json'
import type shell from './locales/en/shell.json'
import { SOURCE_LOCALE, type Locale } from './locales'
import { createTranslator, type Catalog, type Translator } from './translator'

/**
 * The areas of the console, one file per language each. A page downloads
 * only the areas it shows, in the language it is read in.
 *
 * To add one: add its English file and a line here; then the other languages.
 */
export interface Areas {
  /** Sign-in, password and two-factor pages. */
  auth: typeof auth
  /** Names of pages and menu entries (see `nav-labels.ts`). */
  nav: typeof nav
  /** The setup checklist. */
  setup: typeof setup
  /** What surrounds every page: sidebar, header, account menu. */
  shell: typeof shell
}

export type Area = keyof Areas
export type TextKey<A extends Area> = keyof Areas[A] & string
export type AreaTranslator<A extends Area> = Translator<TextKey<A>>

/** A file's keys are its area's; the check holds every language to them. */
export const translatorOf = <A extends Area>(
  translator: Translator
): AreaTranslator<A> => translator as unknown as AreaTranslator<A>

type Loader = (locale: Locale, area: Area) => Promise<Catalog>

const download: Loader = async (locale, area) => {
  // One file per language and area. The path stays a template so the bundler
  // finds them all.
  const module = (await import(`./locales/${locale}/${area}.json`)) as {
    default: Catalog
  }
  if (process.env.NODE_ENV === 'development' && isPseudo())
    return (await import('./pseudo')).pseudoCatalog(module.default)
  return module.default
}

/**
 * In development, `localStorage['temps.pseudo'] = '1'` shows every text
 * accented and longer: one that looks normal is not translated yet, and a
 * layout that breaks would break in German.
 */
function isPseudo(): boolean {
  return globalThis.localStorage?.getItem('temps.pseudo') === '1'
}
let loader: Loader = download

interface Entry {
  promise: Promise<Translator>
  /** Set once loaded. */
  ready?: Translator
  /** Set once a page could not be given any texts. */
  failed?: { error: unknown; at: number }
}

const entries = new Map<string, Entry>()
const entryKey = (locale: Locale, area: Area) => `${locale}/${area}`

/** Here now: a page that needs it shows at once, without its skeleton. */
function settle(entry: Entry, translator: Translator): Translator {
  entry.ready = translator
  return translator
}

function start(key: string, load: () => Promise<Translator>): Entry {
  const entry: Entry = {
    promise: load().then(
      (translator) => settle(entry, translator),
      (error) => {
        // Not kept: the next page that needs it asks again.
        if (entries.get(key) === entry) entries.delete(key)
        throw error
      }
    ),
  }
  // Whoever shows the text handles the failure; loading ahead must not
  // report it as unhandled.
  entry.promise.catch(() => undefined)
  entries.set(key, entry)
  return entry
}

/** One area in exactly this language; rejects when it cannot be downloaded. */
export function loadText(locale: Locale, area: Area): Entry {
  const key = entryKey(locale, area)
  return (
    entries.get(key) ??
    start(key, async () => createTranslator(locale, await loader(locale, area)))
  )
}

const fallbacks = new Map<string, Entry>()

/**
 * How long a page keeps the error of texts that could not be downloaded.
 * Asking again on the very next render would repeat the download forever
 * instead of showing what went wrong.
 */
const FAILURE_KEPT_MS = 5_000

/**
 * The same for a page being shown: when the language's file cannot be
 * downloaded the page is shown in English rather than not at all.
 */
export function textForPage(locale: Locale, area: Area): Entry {
  const key = entryKey(locale, area)
  const loaded = entries.get(key)
  if (loaded?.ready) return loaded
  // Once a file has failed, its page keeps the English it is shown in; asking
  // again on every render would repeat a failing download.
  const shown = fallbacks.get(key)
  if (
    shown &&
    !(shown.failed && Date.now() - shown.failed.at > FAILURE_KEPT_MS)
  )
    return shown
  const wanted = loadText(locale, area).promise
  const entry: Entry = {
    promise: (locale === SOURCE_LOCALE
      ? wanted
      : wanted.catch(() => loadText(SOURCE_LOCALE, area).promise)
    ).then(
      (translator) => settle(entry, translator),
      (error) => {
        entry.failed = { error, at: Date.now() }
        throw error
      }
    ),
  }
  entry.promise.catch(() => undefined)
  fallbacks.set(key, entry)
  return entry
}

/** The areas loaded so far in `locale`: what a switch must have ready. */
export function loadedAreas(locale: Locale): Area[] {
  const prefix = `${locale}/`
  return [...new Set([...entries.keys(), ...fallbacks.keys()])]
    .filter((key) => key.startsWith(prefix))
    .map((key) => key.slice(prefix.length) as Area)
}

/**
 * Run `show` with an area's texts, for code that is not a component (a toast
 * from a helper): at once when they are loaded, else when they are.
 */
export function whenText<A extends Area>(
  locale: Locale,
  area: A,
  show: (t: AreaTranslator<A>) => void
): void {
  const entry = textForPage(locale, area)
  if (entry.ready) show(translatorOf(entry.ready))
  else
    entry.promise
      .then((t) => show(translatorOf(t)))
      .catch((error) => console.error(`No texts for ${area}`, error))
}

/** Add texts without a download. The tests register English this way. */
export function registerText(locale: Locale, area: Area, catalog: Catalog) {
  const translator = createTranslator(locale, catalog)
  const entry: Entry = { promise: Promise.resolve(translator) }
  settle(entry, translator)
  entries.set(entryKey(locale, area), entry)
}

/** For tests: forget everything loaded and, with `next`, load from there. */
export function resetTextForTest(next?: Loader) {
  entries.clear()
  fallbacks.clear()
  loader = next ?? download
}
