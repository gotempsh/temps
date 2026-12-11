// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { colors, icons } from '../ui/output.js'
import { stopSpinner } from '../ui/spinner.js'
import { EXIT_FAILURE, EXIT_INTERRUPTED } from './exit-status.js'

export class CliError extends Error {
  constructor(
    message: string,
    public code: string = 'CLI_ERROR',
    public exitCode: number = 1
  ) {
    super(message)
    this.name = 'CliError'
  }
}

export class AuthenticationError extends CliError {
  constructor(message: string = 'Authentication required') {
    super(message, 'AUTH_ERROR', 1)
    this.name = 'AuthenticationError'
  }
}

export class ApiError extends CliError {
  constructor(
    message: string,
    public statusCode?: number,
    public details?: unknown
  ) {
    super(message, 'API_ERROR', 1)
    this.name = 'ApiError'
  }
}

export class ConfigError extends CliError {
  constructor(message: string) {
    super(message, 'CONFIG_ERROR', 1)
    this.name = 'ConfigError'
  }
}

export class ValidationError extends CliError {
  constructor(message: string) {
    super(message, 'VALIDATION_ERROR', 1)
    this.name = 'ValidationError'
  }
}

/**
 * How an interactive prompt (Inquirer) ended without an answer, or null when
 * `error` is not a prompt error. Ctrl+C is an interrupt (130); a prompt that
 * could not be answered because stdin closed or is not a terminal is a
 * failure (1); a prompt cancelled by its own code is a cancellation (1).
 */
export function promptExit(error: unknown): { code: number; message: string } | null {
  if (!(error instanceof Error)) return null
  switch (error.name) {
    case 'ExitPromptError':
      if (/SIGINT/.test(error.message)) return { code: EXIT_INTERRUPTED, message: 'Cancelled' }
      return {
        code: EXIT_FAILURE,
        message:
          'A prompt could not be answered because stdin closed or is not an interactive terminal. ' +
          'Run the command from a terminal, or pass the flags it asks for (and --yes where supported).',
      }
    case 'AbortPromptError':
      return { code: EXIT_INTERRUPTED, message: 'Cancelled' }
    case 'CancelPromptError':
      return { code: EXIT_FAILURE, message: 'Cancelled' }
    default:
      return null
  }
}

/** Report an error that ended the command and exit with its code (never 0). */
export function handleError(error: unknown): never {
  // A spinner left running would overwrite the message below.
  stopSpinner()

  const prompt = promptExit(error)
  if (prompt) {
    console.error(`\n${icons.error} ${colors.error(prompt.message)}`)
    process.exit(prompt.code)
  }

  if (error instanceof CliError) {
    console.error(`\n${icons.error} ${colors.error(error.message)}`)
    if (error instanceof ApiError && error.details) {
      console.error(colors.muted(JSON.stringify(error.details, null, 2)))
    }
    // A CliError built with exit code 0 would report a failure as success.
    process.exit(error.exitCode === 0 ? EXIT_FAILURE : error.exitCode)
  }

  if (error instanceof Error) {
    console.error(`\n${icons.error} ${colors.error(error.message)}`)
    if (process.env.DEBUG) {
      console.error(colors.muted(error.stack ?? ''))
    }
    process.exit(1)
  }

  console.error(`\n${icons.error} ${colors.error('An unexpected error occurred')}`)
  console.error(colors.muted(String(error)))
  process.exit(1)
}

export function assertNever(value: never): never {
  throw new CliError(`Unexpected value: ${value}`)
}
