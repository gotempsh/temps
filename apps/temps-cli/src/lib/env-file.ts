// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Shared .env file parsing utility.
 * Handles comments, empty lines, quoted values, and escape sequences.
 */
import { existsSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'

/**
 * The leading quoted token of `value`, or null. The value ends at a matching
 * quote followed only by whitespace and an optional `# comment`. A quote
 * preceded by a backslash is an escape (`"say \" # tag"` keeps its interior
 * quote) unless no unescaped closing quote follows, in which case the
 * backslash is literal and the first such quote closes (`'C:\' # c` -> `C:\`).
 * Genuinely ambiguous text such as `'C:\' # it's` reads the later quote as the
 * closing one.
 */
function closedQuoted(value: string): string | null {
  const quote = value[0]
  if (quote !== '"' && quote !== "'") return null
  let firstClosing: number | null = null
  let backslashes = 0
  for (let i = 1; i < value.length; i++) {
    const c = value[i]
    if (c === '\\') {
      backslashes++
      continue
    }
    const escaped = backslashes % 2 === 1
    backslashes = 0
    if (c !== quote || !/^\s*(#.*)?$/.test(value.slice(i + 1))) continue
    if (!escaped) return value.slice(0, i + 1)
    firstClosing ??= i
  }
  return firstClosing === null ? null : value.slice(0, firstClosing + 1)
}

/**
 * Parse a .env file content string into a key-value record.
 * Supports: comments (#), inline comments, `export ` prefix, empty lines, KEY=VALUE, single/double quoted values,
 * escape sequences (\n, \", \').
 */
export function parseEnvFile(content: string): Record<string, string> {
  const variables: Record<string, string> = {}

  for (const line of content.split('\n')) {
    const trimmed = line.trim()

    // Skip empty lines and comments
    if (!trimmed || trimmed.startsWith('#')) continue

    // Parse KEY=VALUE
    // An optional shell-style `export ` prefix is not part of the name.
    const match = trimmed.replace(/^export\s+/, '').match(/^([^=]+)=(.*)$/)
    if (!match) continue

    const [, key, rawValue] = match
    if (!key || rawValue === undefined) continue

    let value = rawValue.trim()
    // `KEY= # note`: whitespace then `#` is a comment on an empty value
    if (value.startsWith('#') && /^\s/.test(rawValue)) value = ''

    // Quoted value, optionally followed by an inline comment. The value ends
    // at the first matching quote that is followed only by whitespace and an
    // optional `# comment`; see `closedQuoted` for how escapes are read.
    const quoted = closedQuoted(value)
    if (quoted) {
      value = quoted
    } else if (!/^["']/.test(value)) {
      // Unquoted value: ` #` starts an inline comment
      value = value.replace(/\s+#.*$/, '')
    }

    // Handle quoted values
    if (
      (value.startsWith('"') && value.endsWith('"')) ||
      (value.startsWith("'") && value.endsWith("'"))
    ) {
      value = value
        .slice(1, -1)
        .replace(/\\n/g, '\n')
        .replace(/\\"/g, '"')
        .replace(/\\'/g, "'")
    }

    variables[key.trim()] = value
  }

  return variables
}

/**
 * Read and parse a .env file from disk.
 * Returns null if the file doesn't exist.
 */
export function readEnvFile(filePath: string): Record<string, string> | null {
  const resolved = resolve(filePath)
  if (!existsSync(resolved)) {
    return null
  }
  const content = readFileSync(resolved, 'utf-8')
  return parseEnvFile(content)
}

/**
 * Look for common .env file names in a directory.
 * Returns the paths of files that exist, ordered by priority.
 */
export function findEnvFiles(dir?: string): string[] {
  const cwd = dir ?? process.cwd()
  const candidates = ['.env', '.env.local', '.env.development', '.env.example']
  const found: string[] = []

  for (const name of candidates) {
    const fullPath = resolve(cwd, name)
    if (existsSync(fullPath)) {
      found.push(name)
    }
  }

  return found
}
