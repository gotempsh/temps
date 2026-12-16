// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { type EnvParseError, parseEnvText } from '@/lib/raw-env-editor'

export interface ParsedEnvVariable {
  key: string
  value: string
  selected: boolean
}

export interface ImportedEnvFile {
  variables: ParsedEnvVariable[]
  /** Lines that were not imported, with why. */
  errors: EnvParseError[]
}

/**
 * Reads pasted or uploaded `.env` content for the import dialog with the same
 * parser as the raw editor, so both accept the same files: an `export ` prefix
 * is dropped, quoted values may span lines, and a key set twice is reported
 * instead of being listed (and created) twice. Variables whose key already
 * exists start unselected.
 *
 * Pasted text is usually the console's Copy as .env, which escapes every
 * backslash, or a file from `temps envs vars export`, which escapes none; the
 * same `"\\d"` means `\d` in one and `\\d` in the other. The parser tells
 * them apart (`detect`) and reads each as its writer meant. A line with an
 * error is reported and never offered for import.
 */
export function parseImportedEnv(
  content: string,
  existingKeys?: ReadonlySet<string>
): ImportedEnvFile {
  const { entries, errors } = parseEnvText(content, 'detect')
  return {
    variables: entries.map(({ key, value }) => ({
      key,
      value,
      selected: !(existingKeys?.has(key) ?? false),
    })),
    errors,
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
