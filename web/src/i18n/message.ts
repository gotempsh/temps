// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The format of a translated message, a small subset of ICU MessageFormat:
 *
 *   Visit {name}
 *   {count, plural, =0 {No apps} one {# app} other {# apps}}
 *   {kind, select, db {Database} other {Service}}
 *   Read the <link>documentation</link>.
 *
 * Plural forms are the language's own (`Intl.PluralRules`): Russian writes
 * `few` and `many`, Japanese only `other`. `#` is the number, written the
 * language's way.
 *
 * Unlike ICU, an apostrophe is always an apostrophe ("l'{name}" works), and a
 * backslash before `{`, `}`, `<`, `#` or `\` writes that character.
 */

export type Message = readonly MessageNode[]

export type MessageNode =
  | string
  | { type: 'value'; name: string }
  | { type: 'number' }
  | { type: 'tag'; name: string; children: Message }
  | {
      type: 'plural' | 'select'
      name: string
      cases: Readonly<Record<string, Message>>
    }

/** `Object.hasOwn`, which the configured library level does not have. */
export const hasOwn = (object: object, key: string): boolean =>
  Object.prototype.hasOwnProperty.call(object, key)

const NAME = /^[A-Za-z][A-Za-z0-9_]*/
const CASE = /^(?:=\d+|[A-Za-z][A-Za-z0-9_]*)/
const ESCAPABLE = '{}<#\\'

export class MessageSyntaxError extends Error {
  constructor(source: string, position: number, reason: string) {
    super(`${reason} at position ${position} of "${source}"`)
    this.name = 'MessageSyntaxError'
  }
}

/** Parse a message. Throws `MessageSyntaxError`; `i18n:check` runs it on all. */
export function parseMessage(source: string): Message {
  let at = 0
  const fail = (reason: string): never => {
    throw new MessageSyntaxError(source, at, reason)
  }
  const space = () => {
    while (/\s/.test(source[at] ?? '')) at += 1
  }
  const expect = (text: string) => {
    if (!source.startsWith(text, at)) fail(`Expected "${text}"`)
    at += text.length
  }
  const read = (pattern: RegExp, what: string): string => {
    const match = pattern.exec(source.slice(at))
    if (!match) return fail(`Expected ${what}`)
    at += match[0].length
    return match[0]
  }

  /** Nodes up to a closing `}` (in a case), a closing tag, or the end. */
  const nodes = (inCase: boolean, inPlural: boolean, tag?: string): Message => {
    const out: MessageNode[] = []
    let text = ''
    const push = (node: MessageNode) => {
      if (text) out.push(text)
      text = ''
      out.push(node)
    }
    while (at < source.length) {
      const char = source[at]
      if (char === '\\' && ESCAPABLE.includes(source[at + 1] ?? ' ')) {
        text += source[at + 1]
        at += 2
      } else if (char === '{') {
        push(argument(inPlural))
      } else if (char === '}') {
        if (!inCase || tag) fail('Unexpected "}"')
        break
      } else if (char === '#' && inPlural) {
        at += 1
        push({ type: 'number' })
      } else if (source.startsWith('</', at)) {
        if (!tag) fail('Closing tag without an opening one')
        break
      } else if (char === '<' && NAME.test(source.slice(at + 1))) {
        at += 1
        const name = read(NAME, 'a tag name')
        expect('>')
        const children = nodes(inCase, inPlural, name)
        expect(`</${name}>`)
        push({ type: 'tag', name, children })
      } else {
        text += char
        at += 1
      }
    }
    if (text) out.push(text)
    return out
  }

  const argument = (inPlural: boolean): MessageNode => {
    expect('{')
    space()
    const name = read(NAME, 'a value name')
    space()
    if (source[at] === '}') {
      at += 1
      return { type: 'value', name }
    }
    expect(',')
    space()
    const type = read(NAME, '"plural" or "select"')
    if (type !== 'plural' && type !== 'select')
      return fail(`Unknown format "${type}"`)
    space()
    expect(',')
    space()
    const cases: Record<string, Message> = {}
    while (at < source.length && source[at] !== '}') {
      const label = read(CASE, 'a case')
      if (hasOwn(cases, label)) fail(`Repeated case "${label}"`)
      space()
      expect('{')
      cases[label] = nodes(true, inPlural || type === 'plural')
      expect('}')
      space()
    }
    expect('}')
    if (!hasOwn(cases, 'other')) fail('Missing the "other" case')
    return { type, name, cases }
  }

  const message = nodes(false, false)
  if (at < source.length) fail('Unexpected text')
  return message
}

export type MessageValue = string | number

/** The locale's rules a message needs; one set is shared by all of them. */
export interface MessageRules {
  plural: Intl.PluralRules
  number: Intl.NumberFormat
}

const rulesByLocale = new Map<string, MessageRules>()

export function messageRules(locale: string): MessageRules {
  let rules = rulesByLocale.get(locale)
  if (!rules) {
    rules = {
      plural: new Intl.PluralRules(locale),
      number: new Intl.NumberFormat(locale),
    }
    rulesByLocale.set(locale, rules)
  }
  return rules
}

/** The branch a plural or select takes for the values given. */
function branch(
  node: Extract<MessageNode, { cases: unknown }>,
  values: Readonly<Record<string, unknown>> | undefined,
  rules: MessageRules
): { message: Message; count: number | undefined } {
  const value = values?.[node.name]
  const has = (label: string) => hasOwn(node.cases, label)
  if (node.type === 'select') {
    const label = String(value)
    return {
      message: node.cases[has(label) ? label : 'other'],
      count: undefined,
    }
  }
  const count = Number(value)
  const exact = `=${count}`
  const category = rules.plural.select(count)
  const label = has(exact) ? exact : has(category) ? category : 'other'
  return { message: node.cases[label], count }
}

/**
 * A message with its values filled in, as pieces: strings, and whatever
 * `tag` makes of the text inside a tag. A value that was not given stays
 * visible as `{name}`, so it is noticed and the rest still reads.
 */
export function formatMessage<T>(
  message: Message,
  values: Readonly<Record<string, unknown>> | undefined,
  rules: MessageRules,
  tag: (name: string, children: (string | T)[]) => string | T,
  count?: number
): (string | T)[] {
  const out: (string | T)[] = []
  for (const node of message) {
    if (typeof node === 'string') {
      out.push(node)
    } else if (node.type === 'value') {
      const value = values?.[node.name]
      out.push(value === undefined ? `{${node.name}}` : (value as string | T))
    } else if (node.type === 'number') {
      out.push(count === undefined ? '#' : rules.number.format(count))
    } else if (node.type === 'tag') {
      const inner = formatMessage(node.children, values, rules, tag, count)
      out.push(tag(node.name, inner))
    } else {
      const taken = branch(node, values, rules)
      out.push(
        ...formatMessage(
          taken.message,
          values,
          rules,
          tag,
          taken.count ?? count
        )
      )
    }
  }
  return out
}
