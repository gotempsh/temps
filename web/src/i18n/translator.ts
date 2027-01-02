// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Fragment, createElement, type ReactNode } from 'react'
import type { Locale } from './locales'
import {
  formatMessage,
  hasOwn,
  messageRules,
  parseMessage,
  type Message,
  type MessageValue,
} from './message'

/** One area's texts in one language: key to message. */
export type Catalog = Readonly<Record<string, string>>

export type TextValues = Readonly<Record<string, MessageValue>>

/** What `t.rich` takes: values, and a renderer for each tag in the message. */
export type RichValues = Readonly<
  Record<string, ReactNode | ((children: ReactNode) => ReactNode)>
>

export interface Translator<Key extends string = string> {
  /** The text for `key`, with its values filled in. */
  (key: Key, values?: TextValues): string
  /** The same for a text with markup: `<link>…</link>` is drawn by `link`. */
  rich(key: Key, values: RichValues): ReactNode
  /** Whether `key` has a text; for keys that come from data. */
  has(key: string): key is Key
  readonly locale: Locale
}

const PLAIN = /[{<\\]/

/**
 * The texts of one area in one language. Made once per area and language and
 * then shared, so it is a stable value for `useMemo` and effects. A message
 * is parsed the first time it is used; one with nothing to fill in never is.
 */
export function createTranslator<Key extends string = string>(
  locale: Locale,
  catalog: Catalog
): Translator<Key> {
  const parsed = new Map<string, Message>()
  const messageOf = (key: string, text: string): Message => {
    let message = parsed.get(key)
    if (!message) {
      try {
        message = parseMessage(text)
      } catch (error) {
        // `i18n:check` refuses such a file; show the text rather than fail.
        console.error(`Text "${key}" (${locale}) cannot be read`, error)
        message = [text]
      }
      parsed.set(key, message)
    }
    return message
  }
  const textOf = (key: string): string => {
    if (hasOwn(catalog, key)) return catalog[key]
    console.error(`No text "${key}" in ${locale}`)
    return key
  }

  const t = (key: string, values?: TextValues): string => {
    const text = textOf(key)
    if (!PLAIN.test(text)) return text
    return formatMessage<never>(
      messageOf(key, text),
      values,
      messageRules(locale),
      (_name, children) => children.join('')
    ).join('')
  }
  const rich = (key: string, values: RichValues): ReactNode => {
    const text = textOf(key)
    if (!PLAIN.test(text)) return text
    const pieces = formatMessage<ReactNode>(
      messageOf(key, text),
      values,
      messageRules(locale),
      (name, children) => {
        const inner = createElement(Fragment, null, ...children)
        const render = values[name]
        return typeof render === 'function' ? render(inner) : inner
      }
    )
    return createElement(Fragment, null, ...(pieces as ReactNode[]))
  }
  const has = (key: string): key is string => hasOwn(catalog, key)
  return Object.assign(t, { rich, has, locale }) as unknown as Translator<Key>
}
