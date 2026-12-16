// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The process exit status of a CLI run, in one place.
 *
 * - 0: the command did what was asked (help and `--version` included).
 * - 1: it failed. An error thrown from an action, a failed spinner step
 *   (`failSpinner`), a printed failure (`failure()` / `error()`), a deployment
 *   that ended failed, cancelled or timed out, or a confirmation the user
 *   declined (`cancelled()`): the change asked for did not happen.
 * - 130: the user interrupted an interactive prompt with Ctrl+C (128 + SIGINT,
 *   what a shell reports for an interrupted program).
 *
 * Commands do not set `process.exitCode` for these cases themselves: the
 * helpers above call {@link markFailed}, and `run()` in `cli.ts` turns a
 * thrown error or an action that never finished into a non-zero exit.
 */

export const EXIT_SUCCESS = 0
export const EXIT_FAILURE = 1
export const EXIT_INTERRUPTED = 130

/** The exit code set so far, as a number (0 when unset). */
export function currentExitCode(): number {
  const code = Number(process.exitCode ?? 0)
  return Number.isFinite(code) ? code : EXIT_FAILURE
}

/**
 * Make the run exit non-zero. The first failure wins: a later, more generic
 * failure does not overwrite a specific code set earlier.
 */
export function markFailed(code: number = EXIT_FAILURE): void {
  if (currentExitCode() === EXIT_SUCCESS) {
    process.exitCode = code
  }
}
