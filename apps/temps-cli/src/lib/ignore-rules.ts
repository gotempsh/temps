// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * A `.gitignore`-syntax matcher for packaging a local folder.
 *
 * Supports what real ignore files use: comments, `!` negation, a trailing `/`
 * for directories only, patterns anchored by a `/`, `*`, `?`, `**` and
 * `[...]` classes, and one ignore file per directory whose rules apply below
 * it. Last matching rule wins, as in Git. A directory that is ignored is not
 * descended into, so a file under it cannot be re-included (also as in Git).
 */

export interface IgnoreRule {
  /** Directory the ignore file sits in, relative to the root ('' for the root). */
  base: string
  negate: boolean
  dirOnly: boolean
  /** Matches against the path relative to `base` when the pattern has a `/`, else against the name. */
  anchored: boolean
  regex: RegExp
  /** The line as written, for messages. */
  source: string
}

function globToRegexSource(glob: string): string {
  let out = ''
  let i = 0
  while (i < glob.length) {
    const char = glob.charAt(i)
    if (char === '*') {
      if (glob[i + 1] === '*') {
        const atStart = i === 0
        const followedBySlash = glob[i + 2] === '/'
        const atEnd = i + 2 === glob.length
        const precededBySlash = i > 0 && glob[i - 1] === '/'
        if ((atStart || precededBySlash) && followedBySlash) {
          // `**/` : zero or more directories.
          out += '(?:.*/)?'
          i += 3
          continue
        }
        if (precededBySlash && atEnd) {
          // `/**` : everything inside.
          out += '.*'
          i += 2
          continue
        }
        // `**` elsewhere behaves like `*`.
        out += '[^/]*'
        i += 2
        continue
      }
      out += '[^/]*'
      i += 1
      continue
    }
    if (char === '?') {
      out += '[^/]'
      i += 1
      continue
    }
    if (char === '[') {
      const bracket = bracketExpression(glob, i)
      if (bracket) {
        out += bracket.regex
        i = bracket.end
        continue
      }
      out += '\\['
      i += 1
      continue
    }
    if (char === '\\' && i + 1 < glob.length) {
      out += glob.charAt(i + 1).replace(/[.*+?^${}()|[\]\\/]/g, '\\$&')
      i += 2
      continue
    }
    out += char.replace(/[.*+?^${}()|[\]\\/]/g, '\\$&')
    i += 1
  }
  return out
}

/** Parse the content of one ignore file located at `base` (relative to the root). */
export function parseIgnoreFile(content: string, base: string): IgnoreRule[] {
  const rules: IgnoreRule[] = []
  for (const rawLine of content.split(/\r?\n/)) {
    // Trailing spaces are ignored unless escaped.
    let line = rawLine.replace(/(?<!\\)\s+$/, '')
    if (line === '' || line.startsWith('#')) continue
    let negate = false
    if (line.startsWith('!')) {
      negate = true
      line = line.slice(1)
    } else if (line.startsWith('\\!') || line.startsWith('\\#')) {
      line = line.slice(1)
    }
    let dirOnly = false
    if (line.endsWith('/')) {
      dirOnly = true
      line = line.replace(/\/+$/, '')
    }
    if (line === '') continue
    const anchored = line.includes('/')
    if (line.startsWith('/')) line = line.slice(1)
    if (line === '') continue
    try {
      rules.push({
        base,
        negate,
        dirOnly,
        anchored,
        regex: new RegExp(`^${globToRegexSource(line)}$`),
        source: rawLine.trim(),
      })
    } catch {
      // A malformed pattern is skipped, as Git does, rather than failing the upload.
    }
  }
  return rules
}

/**
 * Whether `path` (relative to the root, `/`-separated) is ignored by `rules`.
 * Rules are in file order, outer files first; the last match wins.
 */
export function isIgnored(rules: IgnoreRule[], path: string, isDirectory: boolean): boolean {
  let ignored = false
  const name = path.slice(path.lastIndexOf('/') + 1)
  for (const rule of rules) {
    if (rule.dirOnly && !isDirectory) continue
    let relative = path
    if (rule.base) {
      if (!path.startsWith(`${rule.base}/`)) continue
      relative = path.slice(rule.base.length + 1)
    }
    if (rule.regex.test(rule.anchored ? relative : name)) {
      ignored = !rule.negate
    }
  }
  return ignored
}

/** What each POSIX class git accepts inside a bracket matches, as regex class contents. */
const POSIX_CLASSES: Record<string, string> = {
  alnum: 'A-Za-z0-9',
  alpha: 'A-Za-z',
  blank: ' \\t',
  cntrl: '\\x00-\\x1f\\x7f',
  digit: '0-9',
  graph: '\\x21-\\x7e',
  lower: 'a-z',
  print: '\\x20-\\x7e',
  punct: '!-\\/:-@\\[-`{-~',
  space: ' \\t\\n\\v\\f\\r',
  upper: 'A-Z',
  xdigit: '0-9A-Fa-f',
}

/**
 * The bracket expression starting at `glob[start]` (`[`), as a regex class,
 * and the index just after its closing `]`; `undefined` when it never
 * closes. Handles negation (`!` or `^`), a `]` first in the set, ranges,
 * POSIX classes such as `[:digit:]` and a backslash-escaped character, which
 * is taken literally, as git does. Like git, it never matches a `/`, negated
 * or not: a separator only ever matches itself.
 */
function bracketExpression(glob: string, start: number): { regex: string; end: number } | undefined {
  let i = start + 1
  let negated = false
  if (glob.charAt(i) === '!' || glob.charAt(i) === '^') {
    negated = true
    i += 1
  }
  let body = ''
  let first = true
  while (i < glob.length) {
    const char = glob.charAt(i)
    if (char === ']' && !first) {
      return { regex: `(?!/)[${negated ? '^' : ''}${body}]`, end: i + 1 }
    }
    first = false
    if (char === '[' && glob.charAt(i + 1) === ':') {
      const close = glob.indexOf(':]', i + 2)
      const name = close === -1 ? undefined : glob.slice(i + 2, close)
      const members = name === undefined ? undefined : POSIX_CLASSES[name]
      if (members !== undefined && close !== -1) {
        body += members
        i = close + 2
        continue
      }
    }
    if (char === '\\' && i + 1 < glob.length) {
      body += classLiteral(glob.charAt(i + 1))
      i += 2
      continue
    }
    // Characters a regex class would read specially are taken literally.
    body += char === '[' || char === ']' || char === '^' ? `\\${char}` : char
    i += 1
  }
  return undefined
}

/** `char` as a literal inside a regex class, so `[\d]` means the letter d, not a digit. */
function classLiteral(char: string): string {
  return /[\\\]\[^-]/.test(char) ? `\\${char}` : char
}
