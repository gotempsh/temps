// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The environment the domain form starts on, as the value of its select.
 *
 * A domain being edited keeps its own. A new one starts on the environment
 * Add domain was opened from. Opened from nowhere in particular, it starts on
 * the first environment. When the environment it was opened from is not in
 * the list (it was deleted meanwhile), nothing is selected: the form never
 * picks another environment in its place, the user does.
 */
export function initialEnvironment(
  current: number | undefined,
  preferred: number | undefined,
  environments: { id: number }[] | undefined
): string {
  if (current !== undefined) return current.toString()
  const chosen =
    preferred === undefined
      ? environments?.[0]
      : environments?.find((environment) => environment.id === preferred)
  return chosen?.id.toString() ?? ''
}
