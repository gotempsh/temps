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

/** Whether `text` holds a quote that closes a value opened with `quote`. */
function closesQuote(text: string, quote: '"' | "'"): boolean {
  if (quote === "'") return text.includes("'")
  for (let i = 0; i < text.length; i++) {
    if (text[i] === '\\') {
      i++
      continue
    }
    if (text[i] === '"') return true
  }
  return false
}

/**
 * The file's lines, with a quoted value that spans several physical lines
 * joined back into one logical line (its newlines kept), so no line inside a
 * multi-line value is ever read as a `KEY=value` line of its own. Without
 * this, a line of a multi-line secret (`"db": "postgres://user:pw@db/db?x=y"`,
 * or a Base64 line ending in `=` padding) becomes a variable name, and names
 * are sent to the server and printed in messages.
 *
 * A quote that no later line closes leaves the lines as they were, so a
 * single-line value with a stray quote (`Y='unterminated`) keeps its meaning.
 */
export function logicalEnvLines(content: string): string[] {
  const lines = content.split('\n')
  const logical: string[] = []
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i] as string
    const opened = line
      .trim()
      .replace(/^export\s+/, '')
      .match(/^[^=#][^=]*=\s*(["'])(.*)$/)
    if (opened) {
      const quote = opened[1] as '"' | "'"
      if (!closesQuote(opened[2] as string, quote)) {
        const end = lines.findIndex((next, j) => j > i && closesQuote(next, quote))
        if (end !== -1) {
          logical.push(
            lines
              .slice(i, end + 1)
              .map(part => part.replace(/\r$/, ''))
              .join('\n')
          )
          i = end
          continue
        }
      }
    }
    logical.push(line)
  }
  return logical
}

/**
 * Parse a .env file content string into a key-value record.
 * Supports: comments (#), inline comments, `export ` prefix, empty lines, KEY=VALUE, single/double quoted values,
 * escape sequences (\n, \", \').
 */
export function parseEnvFile(content: string): Record<string, string> {
  const variables: Record<string, string> = {}

  for (const line of logicalEnvLines(content)) {
    const trimmed = line.trim()

    // Skip empty lines and comments
    if (!trimmed || trimmed.startsWith('#')) continue

    // Parse KEY=VALUE (a multi-line value arrives as one logical line)
    // An optional shell-style `export ` prefix is not part of the name.
    const match = trimmed.replace(/^export\s+/, '').match(/^([^=]+)=(.*)$/s)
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
 * What a preview of an imported variable may show about its value: never the
 * value itself, not even its start. A preview is printed before anyone has
 * said whether the value is a secret, and a value's first characters are
 * often the secret (a key prefix, the first line of a private key).
 */
export function describeEnvValue(value: string): string {
  if (value === '') return '(empty)'
  const lines = value.split('\n').length
  const size = `${value.length} character${value.length === 1 ? '' : 's'}`
  return lines > 1 ? `(set, ${size} on ${lines} lines)` : `(set, ${size})`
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
