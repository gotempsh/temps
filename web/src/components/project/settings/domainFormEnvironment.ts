// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The environment the domain form starts on, as the value of its select.
 *
 * A domain being edited keeps its own. A new one starts on the environment
 * Add domain was opened from, when it is one of this project's, and on the
 * first environment otherwise.
 */
export function initialEnvironment(
  current: number | undefined,
  preferred: number | undefined,
  environments: { id: number }[] | undefined
): string {
  if (current !== undefined) return current.toString()
  const chosen =
    environments?.find((environment) => environment.id === preferred) ??
    environments?.[0]
  return chosen?.id.toString() ?? ''
}
