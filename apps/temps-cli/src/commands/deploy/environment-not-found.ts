// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The failure for an `--environment` name the project does not have. Without
 * it the deploy would go on with no environment and the server would pick its
 * default, deploying somewhere the caller did not ask for.
 */
export function environmentNotFound(name: string, projectName: string, environments: Array<{ name: string }>): string {
  const available = environments.map((e) => e.name).join(', ')
  return `Environment "${name}" not found in project "${projectName}". Available: ${available}`
}
