// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { config, credentials } from '../config/store.js'
import { getFeatureMaturity } from '../api/sdk.gen.js'
import type { FeatureMaturity } from '../api/types.gen.js'
import { normalizeApiUrl, setupClient } from './api-client.js'
import { recallMaturity, rememberMaturity } from './feature-maturity-cache.js'

export type { FeatureMaturity } from '../api/types.gen.js'

const COMMAND_FEATURE_KEYS: Readonly<Record<string, string>> = {
  analytics: 'web-analytics',
  funnels: 'funnels',
  surveys: 'surveys',
  errors: 'error-tracking',
  metrics: 'otel-traces-metrics',
  traces: 'otel-traces-metrics',
  notifications: 'notifications-webhooks',
  webhooks: 'notifications-webhooks',
  teams: 'teams',
  'project-groups': 'project-groups',
  instantiations: 'project-groups',
  data: 'database-browser',
  imports: 'competitor-importers',
  'ip-access': 'ip-access-geo',
  incidents: 'status-pages',
  sandbox: 'sandboxes-preview-environments',
  'preview-gateway': 'sandboxes-preview-environments',
  workflow: 'ai-agents-workflows',
  revenue: 'revenue-tracking',
  'session-replay': 'session-replay',
  scans: 'vulnerability-scanning',
  ai: 'ai-chat',
}

/**
 * Subcommands whose feature is less mature than the rest of their group,
 * keyed by `<group> <subcommand>`. They take precedence over the group.
 */
const SUBCOMMAND_FEATURE_KEYS: Readonly<Record<string, string>> = {
  'templates create': 'project-groups',
  'projects hosting': 'project-groups',
}

const announcedGroups = new Set<string>()

export function topLevelCommandName(
  actionCommand: Command,
  rootCommand: Command
): string {
  let command = actionCommand
  while (command.parent && command.parent !== rootCommand) {
    command = command.parent
  }
  return command.name()
}

/**
 * What the maturity notice is about: `templates create` for a subcommand with
 * its own feature, else the top-level group (`analytics`).
 */
export function maturityCommandName(actionCommand: Command, rootCommand: Command): string {
  const group = topLevelCommandName(actionCommand, rootCommand)
  if (actionCommand.parent && actionCommand.parent !== rootCommand) {
    const subcommand = `${group} ${actionCommand.name()}`
    if (SUBCOMMAND_FEATURE_KEYS[subcommand]) return subcommand
  }
  return group
}

export function maturityNotice(
  commandGroup: string,
  registry: readonly FeatureMaturity[]
): string | undefined {
  const featureKey = featureKeyOf(commandGroup)
  if (!featureKey) return undefined
  const feature = registry.find((entry) => entry.key === featureKey)
  if (!feature || feature.maturity === 'stable') return undefined

  const label = feature.maturity === 'beta' ? 'Beta' : 'Experimental'
  const promise =
    feature.maturity === 'beta'
      ? 'Its data model or API may change between releases.'
      : "It may change substantially or be removed; don't build critical workflows on it yet."

  return `[temps] ${label}: ${commandGroup}. ${promise}\n${feature.reason}\n${feature.docs_path}\n`
}

/** The feature a command (see `maturityCommandName`) belongs to, if it can have a notice at all. */
function featureKeyOf(commandName: string): string | undefined {
  return SUBCOMMAND_FEATURE_KEYS[commandName] ?? COMMAND_FEATURE_KEYS[commandName]
}

async function loadFeatureMaturity(commandName: string): Promise<FeatureMaturity[] | undefined> {
  const apiKey = await credentials.getApiKey()
  if (!apiKey) return undefined

  try {
    // For every command, not only for the request below: the command itself
    // starts with the client ready.
    await setupClient()
    // Most commands belong to no listed feature. Nothing the server answers
    // could show a notice for them, so they do not wait for it.
    if (!featureKeyOf(commandName)) return undefined
    const server = normalizeApiUrl(config.get('apiUrl'))
    const remembered = await recallMaturity(server)
    if (remembered) return remembered
    const askedAt = Date.now()
    const { data, error } = await getFeatureMaturity({
      signal: AbortSignal.timeout(1_500),
    })
    // A server (or anything in front of it) that answers 2xx with something
    // other than the registry array must read as "no notice", not crash the
    // target command later in `maturityNotice`.
    if (error || !Array.isArray(data)) return undefined
    await rememberMaturity(server, data, askedAt)
    return data
  } catch {
    // Older servers do not expose maturity metadata. Never make the target
    // command fail merely because its informational notice is unavailable.
    return undefined
  }
}

export async function announceCommandMaturity(
  actionCommand: Command,
  rootCommand: Command
): Promise<void> {
  const commandGroup = maturityCommandName(actionCommand, rootCommand)
  // Bootstrap must not contact any previously selected server, including dry runs.
  if (commandGroup === 'setup') return
  if (announcedGroups.has(commandGroup)) return

  const registry = await loadFeatureMaturity(commandGroup)
  if (!registry) return

  const notice = maturityNotice(commandGroup, registry)
  if (!notice) return

  announcedGroups.add(commandGroup)
  process.stderr.write(notice)
}

export function __resetMaturityNotices(): void {
  announcedGroups.clear()
}
