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
      const close = glob.indexOf(']', i + 2)
      if (close !== -1) {
        let body = glob.slice(i + 1, close)
        if (body.startsWith('!')) body = `^${body.slice(1)}`
        out += `[${body.replace(/\\/g, '\\\\')}]`
        i = close + 1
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
