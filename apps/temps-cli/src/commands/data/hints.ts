// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { sanitizeTerminalText, shellQuote } from '../../ui/terminal.js'

/** Keep each suggested argument intact. If displaying a name would change
 * it, offer help rather than suggesting a different service or table.
 */
export function dataCommandHint(
  action: 'info' | 'containers' | 'tables' | 'rows',
  service: string,
  path?: string,
  entity?: string,
): string {
  const command = `temps data ${action}`
  const names = entity === undefined ? [service] : [service, entity]
  if ([...names, path].some((arg) => arg !== undefined && sanitizeTerminalText(arg) !== arg)) {
    return `${command} --help`
  }

  const args = [command]
  if (path !== undefined) args.push('--path', shellQuote(path))
  if (names.some((name) => name.startsWith('-'))) args.push('--')
  return [...args, ...names.map(shellQuote)].join(' ')
}
