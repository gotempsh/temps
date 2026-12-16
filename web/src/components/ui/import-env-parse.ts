// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  detectEnvTextEscapes,
  type EnvParseError,
  parseEnvText,
} from '@/lib/raw-env-editor'

export interface ParsedEnvVariable {
  key: string
  value: string
  selected: boolean
}

/**
 * Who wrote the text: the console's Copy as .env (`console`, every backslash
 * escaped) or `temps envs vars export` (`cli`, no backslash escaped).
 */
export type EnvTextSource = 'console' | 'cli'

export interface ImportedEnvFile {
  variables: ParsedEnvVariable[]
  /** Lines that were not imported, with why. */
  errors: EnvParseError[]
  /**
   * The text means different things as a console copy and as a CLI export,
   * and nothing in it says which; no variable is offered until the source is
   * given.
   */
  needsSource: boolean
}

/**
 * Reads pasted or uploaded `.env` content for the import dialog with the same
 * parser as the raw editor, so both accept the same files: an `export ` prefix
 * is dropped, quoted values may span lines, and a key set twice is reported
 * instead of being listed (and created) twice. Variables whose key already
 * exists start unselected. A line with an error is reported and never offered.
 *
 * The same `"\\d"` means `\d` in a console copy and `\\d` in a CLI export.
 * Without `source` the text is read as whichever wrote it when the text shows
 * that (`detectEnvTextEscapes`); when it cannot tell, nothing is offered and
 * `needsSource` asks the caller to say which.
 */
export function parseImportedEnv(
  content: string,
  existingKeys?: ReadonlySet<string>,
  source?: EnvTextSource
): ImportedEnvFile {
  const escapes =
    source === undefined
      ? detectEnvTextEscapes(content)
      : source === 'cli'
        ? 'cli-export'
        : 'editor'
  if (escapes === 'ambiguous') {
    return { variables: [], errors: [], needsSource: true }
  }
  const { entries, errors } = parseEnvText(content, escapes)
  return {
    variables: entries.map(({ key, value }) => ({
      key,
      value,
      selected: !(existingKeys?.has(key) ?? false),
    })),
    errors,
    needsSource: false,
  }
}

/** One line for a toast: the first problem, and how many more there are. */
export function describeImportErrors(errors: readonly EnvParseError[]): string {
  if (errors.length === 0) return ''
  const [first] = errors
  const more = errors.length - 1
  const suffix =
    more > 0 ? ` (and ${more} more line${more === 1 ? '' : 's'})` : ''
  return `Line ${first.line}: ${first.message}${suffix}`
}
