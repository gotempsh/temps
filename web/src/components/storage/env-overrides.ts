// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Container environment overrides of a managed service (the `env`
 * parameter), edited as `KEY=VALUE` lines.
 *
 * The server merges an `env` update into the stored overrides: a value sets
 * a variable, `null` removes it, and `***` on a secret-like name keeps the
 * stored value. Detail responses show secret values as `***`, so a line left
 * untouched round-trips without ever exposing the real value.
 */

export const ENV_OVERRIDES_PARAMETER = 'env'

export type EnvOverrides = Record<string, string>

/** Own-key check (the console's TypeScript target predates `Object.hasOwn`). */
function hasOwn(object: object, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(object, key)
}

/**
 * Whether a parameter schema property is an object (the `env` map), in any
 * of the shapes a JSON Schema generator writes an optional map in:
 * `type: "object"`, `type: ["object", "null"]`, or an `anyOf`/`oneOf` with
 * an object branch.
 */
export function isObjectSchemaProperty(prop: {
  type?: unknown
  anyOf?: unknown
  oneOf?: unknown
}): boolean {
  const type = prop?.type
  if (Array.isArray(type) ? type.includes('object') : type === 'object') {
    return true
  }
  return [prop?.anyOf, prop?.oneOf].some(
    (branches) =>
      Array.isArray(branches) &&
      branches.some(
        (branch) =>
          typeof branch === 'object' &&
          branch !== null &&
          isObjectSchemaProperty(branch as { type?: unknown })
      )
  )
}

/**
 * Placeholder for the editor: the schema's first example as `KEY=VALUE`
 * lines, or a generic one when the schema has none.
 */
export function envPlaceholder(prop: { examples?: unknown }): string {
  const examples = Array.isArray(prop?.examples) ? prop.examples : []
  const text = formatEnvText(readEnvOverrides(examples[0]))
  return text || 'TZ=Europe/Madrid'
}

/** The stored overrides from a detail response, ignoring anything malformed. */
export function readEnvOverrides(value: unknown): EnvOverrides {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return {}
  // Null prototype: a variable named `constructor` or `__proto__` is an
  // ordinary own key, never a prototype lookup or setter.
  const result: EnvOverrides = Object.create(null)
  for (const [name, v] of Object.entries(value as Record<string, unknown>)) {
    if (typeof v === 'string') result[name] = v
    else if (typeof v === 'number' || typeof v === 'boolean')
      result[name] = String(v)
  }
  return result
}

/**
 * A value as written after `NAME=`. Values a line cannot hold literally (a
 * line break, surrounding whitespace the editor would hide, a leading quote)
 * are written as a JSON string, which `parseEnvText` reads back unchanged.
 */
function formatEnvValue(value: string): string {
  const needsQuotes =
    /[\r\n]/.test(value) || value !== value.trim() || value.startsWith('"')
  return needsQuotes ? JSON.stringify(value) : value
}

/** One `KEY=VALUE` line per override, sorted by name. */
export function formatEnvText(overrides: EnvOverrides): string {
  return Object.keys(overrides)
    .sort()
    .map((name) => `${name}=${formatEnvValue(overrides[name] ?? '')}`)
    .join('\n')
}

export type ParseEnvResult =
  { ok: true; overrides: EnvOverrides } | { ok: false; error: string }

/**
 * Parse `KEY=VALUE` lines. Blank lines and `#` comments are skipped; the
 * value is everything after the first `=`, kept as typed (spaces included).
 * A value starting with `"` is a JSON string, so it can hold line breaks or
 * surrounding spaces. Name rules beyond "non-empty, no spaces" and the
 * variables each type reserves are enforced by the server, whose error
 * names the variable and why.
 */
export function parseEnvText(text: string): ParseEnvResult {
  const overrides: EnvOverrides = Object.create(null)
  const lines = text.split('\n')
  for (let i = 0; i < lines.length; i++) {
    const line = (lines[i] ?? '').replace(/\r$/, '')
    const trimmed = line.trim()
    if (!trimmed || trimmed.startsWith('#')) continue
    const eq = line.indexOf('=')
    const name = eq < 0 ? '' : line.slice(0, eq).trim()
    if (!name) {
      return { ok: false, error: `Line ${i + 1}: expected KEY=VALUE` }
    }
    if (/\s/.test(name)) {
      return {
        ok: false,
        error: `Line ${i + 1}: "${name}" is not a valid variable name`,
      }
    }
    if (hasOwn(overrides, name)) {
      return { ok: false, error: `Line ${i + 1}: ${name} is set twice` }
    }
    const raw = line.slice(eq + 1)
    if (raw.startsWith('"')) {
      let decoded: unknown
      try {
        decoded = JSON.parse(raw.trimEnd())
      } catch {
        decoded = undefined
      }
      if (typeof decoded !== 'string') {
        return {
          ok: false,
          error: `Line ${i + 1}: the quoted value of ${name} is not a valid JSON string`,
        }
      }
      overrides[name] = decoded
    } else {
      overrides[name] = raw
    }
  }
  return { ok: true, overrides }
}

/**
 * The `env` update that turns `before` into `after`, or `undefined` when
 * nothing changed (so a save that only touches other fields does not send
 * it, and does not show up in the audit log as an override change).
 *
 * Removals are always sent per name (`NAME: null`), never as `env: null`:
 * clearing everything would also drop overrides someone else added after
 * this editor loaded.
 */
export function buildEnvPatch(
  before: EnvOverrides,
  after: EnvOverrides
): Record<string, string | null> | undefined {
  const patch: Record<string, string | null> = Object.create(null)
  for (const name of Object.keys(after)) {
    const value = after[name] as string
    if (!hasOwn(before, name) || before[name] !== value) {
      patch[name] = value
    }
  }
  for (const name of Object.keys(before)) {
    if (!hasOwn(after, name)) patch[name] = null
  }
  return Object.keys(patch).length === 0 ? undefined : patch
}
