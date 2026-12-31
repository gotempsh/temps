// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import chalk from 'chalk'
import { sanitizeTerminalText } from './terminal.js'
import { isQuietMode } from './spinner.js'
import { EXIT_FAILURE, markFailed } from '../utils/exit-status.js'

// In `--json` mode (quietMode === true) any stdout chrome corrupts the
// machine-readable payload. Every stdout-writing helper below short-circuits
// in that mode. `error()` / `warning()` still write to stderr — those don't
// pollute the JSON stream consumers parse.
export const colors = {
  primary: chalk.cyan,
  success: chalk.green,
  warning: chalk.yellow,
  error: chalk.red,
  info: chalk.blue,
  muted: chalk.gray,
  bold: chalk.bold,
  dim: chalk.dim,
}

export const icons = {
  success: chalk.green('✓'),
  error: chalk.red('✗'),
  warning: chalk.yellow('⚠'),
  info: chalk.blue('ℹ'),
  arrow: chalk.cyan('→'),
  bullet: chalk.gray('•'),
  star: chalk.yellow('★'),
  check: chalk.green('✔'),
  cross: chalk.red('✘'),
  rocket: '🚀',
  package: '📦',
  globe: '🌐',
  key: '🔑',
  lock: '🔒',
  folder: '📁',
  file: '📄',
  clock: '🕐',
  sparkles: '✨',
}

export function success(message: string): void {
  if (isQuietMode()) return
  console.log(`${icons.success} ${colors.success(message)}`)
}

/**
 * Print a failure on stderr and make the command exit non-zero. Use it, then
 * `return`, wherever a command gives up: an invalid flag, a missing resource,
 * a rejected request. A `warning()` leaves the exit status alone, so it is for
 * what the command carries on despite.
 */
export function failure(message: string): void {
  console.error(`${icons.error} ${colors.error(message)}`)
  markFailed(EXIT_FAILURE)
}

/** {@link failure} under its older name; both make the command exit non-zero. */
export function error(message: string): void {
  failure(message)
}

/**
 * The user declined a confirmation or chose to cancel: say so and exit 1, so
 * a caller can tell the change asked for did not happen. (Ctrl+C at a prompt
 * exits 130 instead, through `handleError`.) With `toStderr`, for a command
 * whose stdout holds only its JSON result, the message goes to stderr.
 */
export function cancelled(message = 'Cancelled', options: { toStderr?: boolean } = {}): void {
  if (options.toStderr) warning(message)
  else info(message)
  markFailed(EXIT_FAILURE)
}

export function warning(message: string): void {
  console.warn(`${icons.warning} ${colors.warning(message)}`)
}

export function info(message: string): void {
  if (isQuietMode()) return
  console.log(`${icons.info} ${colors.info(message)}`)
}

export function log(message: string): void {
  if (isQuietMode()) return
  console.log(message)
}

export function newline(): void {
  if (isQuietMode()) return
  console.log()
}

export function header(title: string): void {
  if (isQuietMode()) return
  console.log()
  const safeTitle = sanitizeTerminalText(title)
  console.log(colors.bold(safeTitle))
  console.log(colors.muted('─'.repeat(Math.min(safeTitle.length + 4, 60))))
}

export function keyValue(key: string, value: string | number | boolean | null | undefined): void {
  if (isQuietMode()) return
  const displayValue = value === null || value === undefined
    ? colors.muted('not set')
    : sanitizeTerminalText(value)
  console.log(`  ${colors.muted(sanitizeTerminalText(key) + ':')} ${displayValue}`)
}

export function list(items: string[], prefix = icons.bullet): void {
  if (isQuietMode()) return
  items.forEach((item) => console.log(`  ${prefix} ${sanitizeTerminalText(item)}`))
}

export function box(content: string, title?: string): void {
  if (isQuietMode()) return
  const lines = content.split('\n')
  const maxLength = Math.max(...lines.map((l) => l.length), title?.length ?? 0)
  const width = maxLength + 4

  const top = title
    ? `╭─ ${colors.bold(title)} ${'─'.repeat(width - title.length - 4)}╮`
    : `╭${'─'.repeat(width)}╮`

  console.log(colors.muted(top))
  lines.forEach((line) => {
    const padding = ' '.repeat(width - line.length - 2)
    console.log(colors.muted('│') + ` ${line}${padding}` + colors.muted('│'))
  })
  console.log(colors.muted(`╰${'─'.repeat(width)}╯`))
}

/**
 * `json` is the one helper that DOES write in quiet mode — it's the entire
 * point of `--json`. Everything else on stdout is suppressed.
 */
export function json(data: unknown): void {
  console.log(JSON.stringify(data, null, 2))
}

export function formatDate(date: string | Date): string {
  const d = typeof date === 'string' ? new Date(date) : date
  return d.toLocaleString()
}

export function formatRelativeTime(date: string | Date): string {
  const d = typeof date === 'string' ? new Date(date) : typeof date === 'number' ? new Date(date) : date
  const now = new Date()
  const diffMs = now.getTime() - d.getTime()
  const diffSecs = Math.floor(diffMs / 1000)
  const diffMins = Math.floor(diffSecs / 60)
  const diffHours = Math.floor(diffMins / 60)
  const diffDays = Math.floor(diffHours / 24)

  if (diffSecs < 60) return 'just now'
  if (diffMins < 60) return `${diffMins}m ago`
  if (diffHours < 24) return `${diffHours}h ago`
  if (diffDays < 7) return `${diffDays}d ago`
  return d.toLocaleDateString()
}

export function truncate(str: string, maxLength: number): string {
  if (str.length <= maxLength) return str
  return str.slice(0, maxLength - 3) + '...'
}
