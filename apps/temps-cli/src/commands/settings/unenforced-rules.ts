// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps settings unenforced-rules`: rules that are set on the server while
 * the plugin that enforces them is not running, and how to stop being warned.
 */
import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { client, setupClient } from '../../lib/api-client.js'
import { dismissUnenforcedRule, getUnenforcedRules } from '../../api/sdk.gen.js'
import type { UnenforcedRule } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { json, newline, success, warning } from '../../ui/output.js'
import { fail } from '../../lib/command-kit.js'

export interface UnenforcedRulesOptions {
  json?: boolean
  dismiss?: string
}

/** One line per rule, with the name `--dismiss` takes. */
export function ruleLines(rules: UnenforcedRule[]): string[] {
  return rules.map((rule) => `  ${rule.label} (${rule.key}), set since ${rule.since}`)
}

export function registerUnenforcedRulesCommand(settings: Command): void {
  settings
    .command('unenforced-rules')
    .description('List rules that are set on this server while the plugin that enforces them is not running')
    .option('--dismiss <key>', 'Stop the warning about one of them, for every administrator')
    .option('--json', 'Output in JSON format')
    .action(unenforcedRulesAction)
}

async function unenforcedRulesAction(options: UnenforcedRulesOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const key = options.dismiss
  const rules = await withSpinner('Rules...', async () => {
    if (key !== undefined) {
      const removed = await dismissUnenforcedRule({ client, path: { key } })
      if (removed.error) fail(`Could not dismiss the warning about ${key}`, removed.error)
    }
    const current = await getUnenforcedRules({ client })
    if (current.error || !current.data) fail('Could not read the rules', current.error)
    return current.data.rules
  })
  if (options.json) {
    json({ rules })
    return
  }
  if (key !== undefined) success(`The warning about ${key} is dismissed. The rule is still not enforced`)
  newline()
  if (rules.length === 0) {
    success('No rule is set without a plugin that enforces it')
  } else {
    warning('Nothing is refused because of these rules: the plugin that enforces them is not running')
    for (const line of ruleLines(rules)) console.log(line)
  }
  newline()
}
