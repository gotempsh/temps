// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Makes help text safe to place in an MDX page. Shared by `temps docs` and
 * `scripts/generate-docs.ts`, so a placeholder one of them escapes is escaped
 * by the other too.
 */
export function escapeForMdx(text: string): string {
  // Wrap substrings containing curly braces in backticks so MDX
  // doesn't interpret them as JSX expressions.
  const wrapped = text.replace(/('[^']*\{[^']*')/g, '`$1`')
  // Outside code spans, a bare `<name>` placeholder would open a JSX tag.
  return wrapped
    .split(/(`[^`]*`)/)
    .map((part) => (part.startsWith('`') ? part : part.replace(/</g, '&lt;')))
    .join('')
}
