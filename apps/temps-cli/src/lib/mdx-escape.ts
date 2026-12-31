// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Makes help text safe to place in an MDX page. Shared by `temps docs` and
 * `scripts/generate-docs.ts`, so a placeholder one of them escapes is escaped
 * by the other too.
 *
 * MDX reads `<` as the start of a JSX tag and `{` as an expression, so prose
 * with a placeholder such as `worker-<random>` would not compile. Inline code
 * is literal in MDX and stays as written.
 */
export function escapeForMdx(text: string): string {
  return text
    .split(/(`[^`]*`)/)
    .map((part, index) => (index % 2 === 1 ? part : part.replace(/[<{]/g, '\\$&')))
    .join('')
}

/**
 * Makes help text safe to place in a Markdown page, where a placeholder such
 * as `<source>` is read as an HTML tag and shows as nothing.
 */
export function escapeForMarkdown(text: string): string {
  return text
    .split(/(`[^`]*`)/)
    .map((part, index) => (index % 2 === 1 ? part : part.replace(/<(?=[A-Za-z/!?])/g, '\\<')))
    .join('')
}
