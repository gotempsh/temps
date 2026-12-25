// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * How the server's host policy file (ADR-135) affects one Compose check.
 *
 * - `free`: the project decides.
 * - `pinned`: the host policy keeps it enforced; no exception can be saved.
 * - `inactive_exception`: the project stored an exception before the host
 *   policy pinned the check. It is kept but does not apply while the pin
 *   lasts.
 */
export type ComposeCheckHostState = 'free' | 'pinned' | 'inactive_exception'

export function composeCheckHostState(
  checkId: string,
  disabled: readonly string[],
  pinned: readonly string[]
): ComposeCheckHostState {
  if (!pinned.includes(checkId)) return 'free'
  return disabled.includes(checkId) ? 'inactive_exception' : 'pinned'
}

/** The exceptions that actually apply: stored ones the host does not pin. */
export function effectiveDisabledChecks<T extends string>(
  disabled: readonly T[],
  pinned: readonly string[]
): T[] {
  return disabled.filter((id) => !pinned.includes(id))
}

/**
 * The policy to save after turning one check on or off. A save replaces the
 * whole list, so every other stored exception is sent back as it was,
 * including those the host policy suspends: one machine's file must not
 * delete a project's setting as a side effect of an unrelated change.
 */
export function nextDisabledChecks<T extends string>(
  disabled: readonly T[],
  change: { id: T; enforce: boolean }
): T[] {
  return change.enforce
    ? disabled.filter((id) => id !== change.id)
    : [...new Set([...disabled, change.id])]
}
