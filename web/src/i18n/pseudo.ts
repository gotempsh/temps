// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { parseMessage, type Message } from './message'
import type { Catalog } from './translator'

const ACCENTED: Record<string, string> = {
  a: 'á',
  c: 'ç',
  e: 'é',
  i: 'í',
  n: 'ñ',
  o: 'ö',
  s: 'š',
  u: 'ü',
  y: 'ý',
  A: 'Á',
  C: 'Ç',
  E: 'É',
  I: 'Í',
  N: 'Ñ',
  O: 'Ö',
  S: 'Š',
  U: 'Ü',
  Y: 'Ý',
}

const words = (text: string) =>
  text
    .replace(/[A-Za-z]/g, (letter) => ACCENTED[letter] ?? letter)
    .replace(/[{}<#\\]/g, '\\$&')

/** The message again, its words accented and its syntax as it was. */
function write(message: Message): string {
  return message
    .map((node) => {
      if (typeof node === 'string') return words(node)
      if (node.type === 'number') return '#'
      if (node.type === 'value') return `{${node.name}}`
      if (node.type === 'tag')
        return `<${node.name}>${write(node.children)}</${node.name}>`
      const cases = Object.entries(node.cases).map(
        ([label, inner]) => `${label} {${write(inner)}}`
      )
      return `{${node.name}, ${node.type}, ${cases.join(' ')}}`
    })
    .join('')
}

/** One message accented and a third longer, still a valid message. */
export function pseudoText(text: string): string {
  return `[${write(parseMessage(text))}${'~'.repeat(Math.ceil(text.length / 3))}]`
}

/** See `isPseudo` in `catalogs.ts`. */
export function pseudoCatalog(catalog: Catalog): Catalog {
  return Object.fromEntries(
    Object.entries(catalog).map(([key, text]) => [key, pseudoText(text)])
  )
}
