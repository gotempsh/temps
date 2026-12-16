// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, spyOn, test } from 'bun:test'
import { EXIT_FAILURE, EXIT_INTERRUPTED, currentExitCode, markFailed } from './exit-status.js'
import { CliError, handleError, promptExit } from './errors.js'
import { cancelled, error, failure, info, success, warning } from '../ui/output.js'
import { failSpinner, setQuietMode, startSpinner, succeedSpinner, warnSpinner } from '../ui/spinner.js'

/** An error shaped like the ones Inquirer's prompts reject with (matched by name). */
const promptError = (name: string, message = '') => Object.assign(new Error(message), { name })

let spies: Array<{ mockRestore(): void }> = []

beforeEach(() => {
  process.exitCode = 0
  setQuietMode(true)
  spies = [
    spyOn(console, 'log').mockImplementation(() => {}),
    spyOn(console, 'error').mockImplementation(() => {}),
    spyOn(console, 'warn').mockImplementation(() => {}),
  ]
})

afterEach(() => {
  spies.forEach((spy) => spy.mockRestore())
  setQuietMode(false)
  process.exitCode = 0
})

describe('markFailed', () => {
  test('sets exit code 1 by default', () => {
    markFailed()
    expect(currentExitCode()).toBe(EXIT_FAILURE)
  })

  test('keeps the first non-zero code', () => {
    markFailed(EXIT_INTERRUPTED)
    markFailed(EXIT_FAILURE)
    expect(currentExitCode()).toBe(EXIT_INTERRUPTED)
  })
})

describe('the output helpers decide the exit status', () => {
  test('failure() and error() make the command exit 1', () => {
    failure('Invalid project ID')
    expect(currentExitCode()).toBe(1)
    process.exitCode = 0
    error('Environment "staging" not found')
    expect(currentExitCode()).toBe(1)
  })

  test('cancelled() makes a declined confirmation exit 1', () => {
    cancelled()
    expect(currentExitCode()).toBe(1)
  })

  test('a failed spinner step makes the command exit 1, even with no spinner running', () => {
    startSpinner('Fetching project...')
    failSpinner('Project not found')
    expect(currentExitCode()).toBe(1)
    process.exitCode = 0
    failSpinner('Nothing was running')
    expect(currentExitCode()).toBe(1)
  })

  test('warnings, info, success and a warned or succeeded step leave the exit status at 0', () => {
    warning('Changing the image recreates the container')
    info('Using project web')
    success('Done')
    startSpinner('Loading branches...')
    warnSpinner('Could not load branches, using default')
    startSpinner('Fetching project...')
    succeedSpinner('Found project')
    expect(currentExitCode()).toBe(0)
  })
})

describe('handleError', () => {
  let exit: ReturnType<typeof spyOn>
  beforeEach(() => {
    exit = spyOn(process, 'exit').mockImplementation(((code?: number) => {
      throw new Error(`exit ${code}`)
    }) as typeof process.exit)
  })
  afterEach(() => exit.mockRestore())

  const exitCodeOf = (err: unknown): number => {
    try {
      handleError(err)
    } catch (thrown) {
      const match = /^exit (\d+)$/.exec((thrown as Error).message)
      if (match) return Number(match[1])
      throw thrown
    }
    throw new Error('handleError returned')
  }

  test('an error thrown by a command exits 1', () => {
    expect(exitCodeOf(new Error('boom'))).toBe(1)
    expect(exitCodeOf('not even an Error')).toBe(1)
  })

  test('a CliError exits with its own code, never 0', () => {
    expect(exitCodeOf(new CliError('bad flag', 'CLI_ERROR', 2))).toBe(2)
    expect(exitCodeOf(new CliError('bad flag', 'CLI_ERROR', 0))).toBe(1)
  })

  test('Ctrl+C at a prompt exits 130', () => {
    expect(exitCodeOf(promptError('ExitPromptError', 'User force closed the prompt with SIGINT'))).toBe(130)
    expect(exitCodeOf(promptError('AbortPromptError', 'Prompt was aborted'))).toBe(130)
  })

  test('a prompt that stdin closed under exits 1 and says how to run unattended', () => {
    const err = promptError('ExitPromptError', 'User force closed the prompt with 0 null')
    expect(exitCodeOf(err)).toBe(1)
    expect(promptExit(err)?.message).toContain('pass the flags it asks for')
    expect(exitCodeOf(promptError('CancelPromptError', 'Prompt was canceled'))).toBe(1)
  })
})
