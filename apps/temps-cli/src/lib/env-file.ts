// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Shared .env file parsing utility.
 * Handles comments, empty lines, quoted values, and escape sequences.
 */
import { existsSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'

/**
 * Single-pass scanner for a quoted right-hand side. Returns the decoded value,
 * or null when `rhs` is not a closed quoted value followed by only whitespace
 * and an optional `# comment` (the caller then keeps `rhs` raw).
 *
 * - Double quotes: a backslash escapes the next character, so `\"` never
 *   closes the value; it closes at the first unescaped `"`. `\n`, `\"` and
 *   `\'` are decoded, and `\\n` (as the exporters write a backslash before a
 *   newline) is decoded to a backslash and a newline; any other backslash pair
 *   is kept as written.
 *   Limitation: `"C:\" # c` is unterminated (the backslash escapes the quote)
 *   and stays raw.
 * - Single quotes: contents are literal (so `\n` stays two characters, a
 *   deliberate change aligned with dotenv and shells) with no escapes, and the
 *   value closes at the first `'`. So `'C:\' # c` is `C:\`. Exception: when
 *   that first `'` follows a backslash and another `'` comes later, the text
 *   is ambiguous (`'C:\'` and `'it\'s'` cannot both be supported); it is
 *   never cut, but kept whole without decoding: `'say \' # tag'` is
 *   `say \' # tag`. A value that then does not close cleanly, such as
 *   `'it\'s fine' # c`, stays raw.
 */
function scanQuoted(rhs: string): string | null {
  const quote = rhs[0]
  if (quote !== '"' && quote !== "'") return null
  let out = ''
  for (let i = 1; i < rhs.length; i++) {
    const c = rhs[i] as string
    if (quote === '"' && c === '\\') {
      const next = rhs[i + 1]
      if (next === undefined) return null
      if (next === '\\' && rhs[i + 2] === 'n') {
        // `temps envs vars export` writes a backslash before a newline as
        // two backslashes and `n`; read it back as that backslash + newline.
        out += '\\\n'
        i += 2
        continue
      }
      out += next === 'n' ? '\n' : next === '"' || next === "'" ? next : c + next
      i++
    } else if (c === quote) {
      if (!/^\s*(#.*)?$/.test(rhs.slice(i + 1))) return null
      if (quote === "'" && rhs[i - 1] === '\\' && rhs.indexOf("'", i + 1) !== -1) {
        // ambiguous backslash before the first quote: keep the whole text
        return rhs.endsWith("'") ? rhs.slice(1, -1) : rhs
      }
      return out
    } else {
      out += c
    }
  }
  return null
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

    // Quoted value (optionally followed by an inline comment); see `scanQuoted`.
    const quoted = scanQuoted(value)
    if (quoted !== null) {
      value = quoted
    } else {
      if (!/^["']/.test(value)) {
        // Unquoted value: ` #` starts an inline comment
        value = value.replace(/\s+#.*$/, '')
      }
      // Raw fallback keeps the long-standing handling of a value that merely
      // starts and ends with the same quote.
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
