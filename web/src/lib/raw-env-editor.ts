// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  EnvironmentResponse,
  EnvironmentVariableResponse,
} from '@/api/client/types.gen'

/**
 * `.env` text <-> variables for the raw editor.
 *
 * The editor shows an environment's variables as `.env` text, lets the user
 * edit it freely, and turns the edited text back into per-variable API calls.
 * Opening and saving without touching anything must therefore produce zero
 * changes: `parseEnvText(serializeEnvText(x))` returns `x` for every value,
 * including ones with newlines, quotes, backslashes, `#` and surrounding
 * whitespace.
 */

export interface EnvEntry {
  key: string
  value: string
}

export interface EnvParseError {
  /** 1-based line number in the edited text. */
  line: number
  message: string
}

export interface EnvParseResult {
  entries: EnvEntry[]
  errors: EnvParseError[]
}

const KEY_PATTERN = /^[^\s=#"'`]+$/

/**
 * Characters that force quotes so the value round-trips. A backslash does
 * not: unquoted, it is literal to every reader.
 */
function needsQuotes(value: string): boolean {
  return value !== value.trim() || /[\n\r\t"'`#]/.test(value)
}

/**
 * Quotes a value so every reader of the text gets it back unchanged: the raw
 * editor, Import .env, and `temps envs vars import` (Copy as .env text is
 * pasted into all three). Single quotes are literal in each of them, so they
 * are used unless the value holds a `'` or a line break. Only then are double
 * quotes used, with `\\ \" \n \r` escapes; the CLI's reader keeps `\\` as two
 * characters, the one case it does not read back.
 */
function quote(value: string): string {
  if (!/[\n\r']/.test(value)) return `'${value}'`
  const escaped = value
    .replace(/\\/g, '\\\\')
    .replace(/"/g, '\\"')
    .replace(/\n/g, '\\n')
    .replace(/\r/g, '\\r')
  return `"${escaped}"`
}

export function serializeEnvText(entries: readonly EnvEntry[]): string {
  if (entries.length === 0) return ''
  return (
    entries
      .map(({ key, value }) =>
        needsQuotes(value) ? `${key}=${quote(value)}` : `${key}=${value}`
      )
      .join('\n') + '\n'
  )
}

const DOUBLE_QUOTE_ESCAPES: Record<string, string> = {
  n: '\n',
  r: '\r',
  t: '\t',
  '"': '"',
  '\\': '\\',
}

/**
 * How backslashes inside `"double quotes"` are read:
 * - `editor`: `\n \r \t \" \\` are decoded, the inverse of
 *   `serializeEnvText`, which escapes every backslash it writes.
 * - `cli-export`: as `temps envs vars export` writes and the CLI's importer
 *   reads: only `\n`, `\"` and `\'` are decoded, and `\\n` is a backslash
 *   followed by a newline. The exporter never escapes a backslash, so any
 *   other pair (`C:\tools`) is kept as written.
 *
 * The same text can be valid in both with different meanings
 * (`"C:\temp files"`); `detectEnvTextEscapes` tells which one applies when the
 * text shows it.
 */
export type DoubleQuoteEscapes = 'editor' | 'cli-export'

const CLI_EXPORT_ESCAPES: Record<string, string> = {
  n: '\n',
  '"': '"',
  "'": "'",
}

/**
 * Reads a double-quoted value starting just after the opening quote.
 * Returns the decoded value, the text after the closing quote and whether a
 * backslash pair `serializeEnvText` never writes was seen, or `null` when the
 * quote is never closed in `source`. A backslash always takes the next
 * character with it, so `\"` never closes the value.
 */
function readDoubleQuoted(
  source: string,
  escapes: 'editor' | 'cli-export'
): { value: string; rest: string; foreignEscape: boolean } | null {
  let value = ''
  let foreignEscape = false
  for (let index = 0; index < source.length; index++) {
    const char = source[index]
    if (char === '\\' && index + 1 < source.length) {
      const next = source[index + 1]
      if (!(next in DOUBLE_QUOTE_ESCAPES)) foreignEscape = true
      if (escapes === 'cli-export') {
        if (next === '\\' && source[index + 2] === 'n') {
          value += '\\\n'
          index += 2
          continue
        }
        value += CLI_EXPORT_ESCAPES[next] ?? `\\${next}`
        index++
        continue
      }
      const decoded = DOUBLE_QUOTE_ESCAPES[next]
      value += decoded ?? `\\${next}`
      index++
      continue
    }
    if (char === '"') {
      return { value, rest: source.slice(index + 1), foreignEscape }
    }
    value += char
  }
  return null
}

/** What makes `temps envs vars export` quote a value. */
const CLI_QUOTED = /[ #\n"]/

/** A double-quoted value (from after its opening quote) read as the CLI does. */
function cliReading(source: string): string {
  return readDoubleQuoted(source, 'cli-export')?.value ?? ''
}

function isOnlyComment(rest: string): boolean {
  const trimmed = rest.trim()
  return trimmed === '' || trimmed.startsWith('#')
}

/**
 * Parses `.env` text. Follows the common dotenv conventions so a file pasted
 * from elsewhere means what it meant there:
 * - blank lines and `#` comments are ignored, an `export ` prefix is allowed
 * - unquoted values are trimmed and end at ` #` (an inline comment)
 * - `'single'` quotes are literal, `"double"` quotes decode `\n \r \t \" \\`
 *   and may span several lines
 *
 * Unlike a loader, it reports every malformed line and duplicate key instead
 * of skipping or overwriting: the result replaces stored variables, so a
 * silently dropped line would delete one. A line with an error is never an
 * entry, not even the part of it before the error.
 */
export function parseEnvText(
  text: string,
  escapes: DoubleQuoteEscapes = 'editor'
): EnvParseResult {
  const { entries, errors } = parseEnvLines(text, escapes)
  return { entries, errors }
}

/**
 * Which escapes `text` was written with, when it shows it:
 * - `cli-export` when it cannot be the console's Copy as .env: inside double
 *   quotes `serializeEnvText` writes no backslash pair but `\n \r \t \" \\`
 *   (`\t` in earlier versions), so any other pair (`"\d+"`,
 *   `"C:\Program Files"`) rules it out.
 * - `editor` when it cannot be `temps envs vars export`, which quotes a value
 *   only for a space, `#`, newline or `"`: a quoted value with a backslash and
 *   none of those (`"\\d+\\s"`) was not written by it. Also when both readings
 *   give the same variables, so the choice changes nothing.
 * - `ambiguous` otherwise: the text is valid in both with different meanings
 *   (`"C:\temp files"`), and whoever is importing it has to say which.
 */
export function detectEnvTextEscapes(
  text: string
): DoubleQuoteEscapes | 'ambiguous' {
  const asEditor = parseEnvLines(text, 'editor')
  if (asEditor.notConsole && !asEditor.notCli) return 'cli-export'
  if (asEditor.notCli && !asEditor.notConsole) return 'editor'
  const asCli = parseEnvLines(text, 'cli-export')
  const same =
    asEditor.entries.length === asCli.entries.length &&
    asEditor.entries.every(
      (entry, index) =>
        entry.key === asCli.entries[index].key &&
        entry.value === asCli.entries[index].value
    )
  return same ? 'editor' : 'ambiguous'
}

/**
 * `parseEnvText` with one escape rule, plus what the text shows about its
 * writer (see `detectEnvTextEscapes`).
 */
function parseEnvLines(
  text: string,
  escapes: DoubleQuoteEscapes
): EnvParseResult & { notConsole: boolean; notCli: boolean } {
  let notConsole = false
  let notCli = false
  const lines = text.replace(/\r\n/g, '\n').split('\n')
  const entries: EnvEntry[] = []
  const errors: EnvParseError[] = []
  const firstLineByKey = new Map<string, number>()

  for (let index = 0; index < lines.length; index++) {
    const lineNumber = index + 1
    const trimmed = lines[index].trim()
    if (!trimmed || trimmed.startsWith('#')) continue

    const assignment = trimmed.replace(/^export\s+/, '')
    const equals = assignment.indexOf('=')
    if (equals < 0) {
      errors.push({
        line: lineNumber,
        message: 'Expected KEY=value',
      })
      continue
    }
    const key = assignment.slice(0, equals).trim()
    if (!KEY_PATTERN.test(key)) {
      errors.push({
        line: lineNumber,
        message: key
          ? `"${key}" is not a valid variable name`
          : 'Variable name is missing before "="',
      })
      continue
    }

    const raw = assignment.slice(equals + 1).trimStart()
    let value: string

    if (raw.startsWith('"')) {
      // A double-quoted value may continue on the following lines.
      let source = raw.slice(1)
      let parsed = readDoubleQuoted(source, escapes)
      let lastLine = index
      while (!parsed && lastLine + 1 < lines.length) {
        lastLine++
        source += `\n${lines[lastLine]}`
        parsed = readDoubleQuoted(source, escapes)
      }
      if (!parsed) {
        errors.push({
          line: lineNumber,
          message: `Value of ${key} opens a " that is never closed`,
        })
        break
      }
      index = lastLine
      if (parsed.foreignEscape) notConsole = true
      if (source.includes('\\') && !CLI_QUOTED.test(cliReading(source))) {
        notCli = true
      }
      if (!isOnlyComment(parsed.rest)) {
        errors.push({
          line: lastLine + 1,
          message: `Unexpected text after the closing " of ${key}`,
        })
        continue
      }
      value = parsed.value
    } else if (raw.startsWith("'")) {
      const closing = raw.indexOf("'", 1)
      if (closing < 0) {
        errors.push({
          line: lineNumber,
          message: `Value of ${key} opens a ' that is never closed`,
        })
        continue
      }
      if (!isOnlyComment(raw.slice(closing + 1))) {
        errors.push({
          line: lineNumber,
          message: `Unexpected text after the closing ' of ${key}`,
        })
        continue
      }
      value = raw.slice(1, closing)
    } else {
      const comment = raw.search(/\s#/)
      value = (comment < 0 ? raw : raw.slice(0, comment)).trim()
    }

    const firstLine = firstLineByKey.get(key)
    if (firstLine !== undefined) {
      errors.push({
        line: lineNumber,
        message: `${key} is already set on line ${firstLine}`,
      })
      continue
    }
    firstLineByKey.set(key, lineNumber)
    entries.push({ key, value })
  }

  return { entries, errors, notConsole, notCli }
}

type Variable = Pick<
  EnvironmentVariableResponse,
  'id' | 'key' | 'environments' | 'include_in_preview' | 'is_secret'
>
type Environment = Pick<EnvironmentResponse, 'id' | 'name' | 'is_preview'>

/** A variable as the raw editor sees it in one environment. */
export interface RawEditorVariable {
  variable: Variable
  /** Applies only because every preview environment inherits it. */
  inherited: boolean
}

/**
 * The variables that reach `environment`, one per key. An explicit binding
 * shadows a preview-inherited variable with the same key, matching what the
 * table shows for the environment.
 */
export function rawEditorVariables(
  variables: readonly Variable[],
  environment: Environment
): RawEditorVariable[] {
  const byKey = new Map<string, RawEditorVariable>()
  for (const variable of variables) {
    const explicit = variable.environments.some(
      (entry) => entry.id === environment.id
    )
    const inherited =
      !explicit && environment.is_preview && variable.include_in_preview
    if (!explicit && !inherited) continue
    const current = byKey.get(variable.key)
    if (current && !current.inherited) continue
    byKey.set(variable.key, { variable, inherited: !explicit })
  }
  return [...byKey.values()].sort((a, b) =>
    a.variable.key.localeCompare(b.variable.key)
  )
}

export type RawEnvChange =
  | { type: 'create'; key: string; value: string }
  | {
      type: 'update'
      variable: Variable
      value: string
      /**
       * Other environments the stored variable also applies to. The value
       * changes there too, since one stored variable backs all of them.
       */
      alsoAffects: string[]
      /** Writes a new value to a write-only secret. */
      replacesSecret: boolean
    }
  | { type: 'delete'; variable: Variable }
  | {
      type: 'unbind'
      variable: Variable
      /** Environment IDs the variable keeps after removing this one. */
      remainingEnvironmentIds: number[]
    }
  | {
      type: 'blocked'
      variable: Variable
      reason: string
    }

/**
 * Turns edited `.env` text into the per-variable changes that make
 * `environment` match it.
 *
 * `revealed` holds the current plaintext of every non-secret variable in
 * scope. Secrets are never revealed, so they are not part of the text: a
 * secret key that is absent stays untouched, and one that is present gets
 * the typed value (a rotation).
 */
export function planRawEnvChanges({
  scoped,
  revealed,
  entries,
  environment,
}: {
  scoped: readonly RawEditorVariable[]
  revealed: ReadonlyMap<number, string>
  entries: readonly EnvEntry[]
  environment: Environment
}): RawEnvChange[] {
  const changes: RawEnvChange[] = []
  const byKey = new Map(scoped.map((entry) => [entry.variable.key, entry]))
  const editedKeys = new Set<string>()

  for (const { key, value } of entries) {
    editedKeys.add(key)
    const existing = byKey.get(key)
    if (!existing) {
      changes.push({ type: 'create', key, value })
      continue
    }
    const { variable, inherited } = existing
    if (!variable.is_secret && revealed.get(variable.id) === value) continue
    if (variable.is_secret && value === '') {
      // The API refuses to seal an empty secret; say so before applying.
      changes.push({
        type: 'blocked',
        variable,
        reason: `${key} is a secret and cannot be set to an empty value. Remove the line to keep its current value.`,
      })
      continue
    }
    // An inherited value lives on the variable's own row, so editing it here
    // also changes every environment that row is bound to.
    const alsoAffects = inherited
      ? [
          ...variable.environments.map((entry) => entry.name),
          'every preview environment',
        ]
      : variable.environments
          .filter((entry) => entry.id !== environment.id)
          .map((entry) => entry.name)
    if (!inherited && variable.include_in_preview && !environment.is_preview) {
      alsoAffects.push('preview environments')
    }
    changes.push({
      type: 'update',
      variable,
      value,
      alsoAffects,
      replacesSecret: variable.is_secret,
    })
  }

  for (const { variable, inherited } of scoped) {
    if (variable.is_secret || editedKeys.has(variable.key)) continue
    if (!revealed.has(variable.id)) {
      // Never delete what the editor did not show: the user did not remove
      // the line, it was never there (its reveal failed, or it was added
      // after the editor opened).
      changes.push({
        type: 'blocked',
        variable,
        reason: `${variable.key} was not loaded into this editor, so it is left unchanged.`,
      })
      continue
    }
    if (inherited) {
      changes.push({
        type: 'blocked',
        variable,
        reason: `${variable.key} is inherited by every preview environment. Turn off preview inheritance for it in the table to remove it.`,
      })
      continue
    }
    const remainingEnvironmentIds = variable.environments
      .map((entry) => entry.id)
      .filter((id) => id !== environment.id)
    if (remainingEnvironmentIds.length > 0) {
      changes.push({ type: 'unbind', variable, remainingEnvironmentIds })
    } else if (variable.include_in_preview) {
      // A variable with no binding is project-wide, so unbinding the last
      // environment would widen it to every environment, production
      // included. Deleting it would silently take it from previews instead.
      changes.push({
        type: 'blocked',
        variable,
        reason: `${variable.key} is only set here and is also passed to preview environments. Turn off preview inheritance for it in the table to remove it.`,
      })
    } else {
      changes.push({ type: 'delete', variable })
    }
  }

  return changes
}

/**
 * Runs `run` over `items` with at most `limit` in flight, keeping results in
 * input order. After the first failure no further item is started -- each
 * call here is an audited reveal, so a refusal (missing permission) must not
 * be repeated for every remaining variable.
 */
export async function mapWithConcurrency<T, R>(
  items: readonly T[],
  limit: number,
  run: (item: T) => Promise<R>,
  signal?: AbortSignal
): Promise<R[]> {
  const results = new Array<R>(items.length)
  let next = 0
  let failed = false
  // Once the caller gives up (the editor closed) nothing new is started;
  // calls already in flight finish.
  const throwIfAborted = () => {
    if (signal?.aborted) {
      throw signal.reason ?? new DOMException('Aborted', 'AbortError')
    }
  }
  const worker = async () => {
    while (!failed && next < items.length) {
      throwIfAborted()
      const index = next++
      try {
        results[index] = await run(items[index])
      } catch (error) {
        failed = true
        throw error
      }
    }
  }
  await Promise.all(
    Array.from({ length: Math.min(limit, items.length) }, worker)
  )
  throwIfAborted()
  return results
}

export interface RawEnvRemovals {
  /** Variables deleted outright: this environment was their only binding. */
  deleted: string[]
  /** Variables only removed from this environment; others keep them. */
  unbound: string[]
}

/** The removals in a change set, which need a delete confirmation. */
export function rawEnvRemovals(
  changes: readonly RawEnvChange[]
): RawEnvRemovals {
  const removals: RawEnvRemovals = { deleted: [], unbound: [] }
  for (const change of changes) {
    if (change.type === 'delete') removals.deleted.push(change.variable.key)
    else if (change.type === 'unbind')
      removals.unbound.push(change.variable.key)
  }
  return removals
}

/** `A, B, C and 2 more`, so a confirmation names what it removes. */
export function summarizeKeys(keys: readonly string[], shown = 3): string {
  if (keys.length <= shown) return keys.join(', ')
  return `${keys.slice(0, shown).join(', ')} and ${keys.length - shown} more`
}

/** The key a change is about, for review rows and failure reports. */
export function rawEnvChangeKey(change: RawEnvChange): string {
  return change.type === 'create' ? change.key : change.variable.key
}

export interface RawEnvApplyResult {
  applied: number
  failures: { key: string; message: string }[]
}

/**
 * Applies `changes` one at a time: additions and edits first, removals last.
 * Once any addition or edit fails, no removal is sent: the failed write can
 * be the new half of a rename (`OLD_KEY` deleted, `NEW_KEY` created), and
 * removing the old key then would lose the value entirely. The skipped
 * removals are reported as failures. Blocked changes are never applied.
 */
export async function applyRawEnvChanges(
  changes: readonly RawEnvChange[],
  run: (change: RawEnvChange) => Promise<void>,
  describeError: (error: unknown) => string
): Promise<RawEnvApplyResult> {
  const result: RawEnvApplyResult = { applied: 0, failures: [] }
  const writes = changes.filter(
    (change) => change.type === 'create' || change.type === 'update'
  )
  const removals = changes.filter(
    (change) => change.type === 'delete' || change.type === 'unbind'
  )
  const attempt = async (change: RawEnvChange) => {
    try {
      await run(change)
      result.applied++
    } catch (error) {
      result.failures.push({
        key: rawEnvChangeKey(change),
        message: describeError(error),
      })
    }
  }
  for (const change of writes) await attempt(change)
  if (result.failures.length > 0) {
    for (const change of removals) {
      result.failures.push({
        key: rawEnvChangeKey(change),
        message: 'Not removed because an earlier change failed',
      })
    }
    return result
  }
  for (const change of removals) await attempt(change)
  return result
}
