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

/** Whether a parameter schema property is an object (the `env` map). */
export function isObjectSchemaProperty(prop: { type?: unknown }): boolean {
  const type = prop?.type
  return Array.isArray(type) ? type.includes('object') : type === 'object'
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
  const result: EnvOverrides = {}
  for (const [name, v] of Object.entries(value as Record<string, unknown>)) {
    if (typeof v === 'string') result[name] = v
    else if (typeof v === 'number' || typeof v === 'boolean')
      result[name] = String(v)
  }
  return result
}

/** One `KEY=VALUE` line per override, sorted by name. */
export function formatEnvText(overrides: EnvOverrides): string {
  return Object.keys(overrides)
    .sort()
    .map((name) => `${name}=${overrides[name]}`)
    .join('\n')
}

export type ParseEnvResult =
  { ok: true; overrides: EnvOverrides } | { ok: false; error: string }

/**
 * Parse `KEY=VALUE` lines. Blank lines and `#` comments are skipped; the
 * value is everything after the first `=`. Name rules beyond "non-empty,
 * no spaces" and the variables each type reserves are enforced by the
 * server, whose error names the variable and why.
 */
export function parseEnvText(text: string): ParseEnvResult {
  const overrides: EnvOverrides = {}
  const lines = text.split('\n')
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i]?.trim() ?? ''
    if (!line || line.startsWith('#')) continue
    const eq = line.indexOf('=')
    if (eq <= 0) {
      return { ok: false, error: `Line ${i + 1}: expected KEY=VALUE` }
    }
    const name = line.slice(0, eq).trim()
    if (/\s/.test(name)) {
      return {
        ok: false,
        error: `Line ${i + 1}: "${name}" is not a valid variable name`,
      }
    }
    if (name in overrides) {
      return { ok: false, error: `Line ${i + 1}: ${name} is set twice` }
    }
    overrides[name] = line.slice(eq + 1)
  }
  return { ok: true, overrides }
}

/**
 * The `env` update that turns `before` into `after`, or `undefined` when
 * nothing changed (so a save that only touches other fields does not send
 * it, and does not show up in the audit log as an override change).
 */
export function buildEnvPatch(
  before: EnvOverrides,
  after: EnvOverrides
): Record<string, string | null> | null | undefined {
  const patch: Record<string, string | null> = {}
  for (const [name, value] of Object.entries(after)) {
    if (before[name] !== value) patch[name] = value
  }
  for (const name of Object.keys(before)) {
    if (!(name in after)) patch[name] = null
  }
  if (Object.keys(patch).length === 0) return undefined
  if (Object.keys(after).length === 0) return null
  return patch
}
