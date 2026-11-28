// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ServicePluginResponse } from '@/api/client/types.gen'
import { servicePluginSummary } from './plugin-services'

/** Why Temps answered for a plugin instead of the plugin's own page. */
export interface PluginFrameProblem {
  title: string
  detail: string
}

const FALLBACK: PluginFrameProblem = {
  title: 'Plugin unavailable',
  detail: 'Temps could not reach this plugin.',
}

/**
 * Why Temps would not open a plugin's page, from the problem it answered
 * the request for the page's address with: the plugin is disabled, waits for
 * an update to be approved or cannot be reached.
 *
 * The console asks before it frames anything, because it cannot look into
 * the frame afterwards: a plugin's page has an origin of its own.
 */
export function pluginPageProblem(error: unknown): PluginFrameProblem {
  if (typeof error !== 'object' || error === null) return FALLBACK
  const { title, detail } = error as Record<string, unknown>
  return {
    title: typeof title === 'string' && title ? title : FALLBACK.title,
    detail: typeof detail === 'string' && detail ? detail : FALLBACK.detail,
  }
}

/** What the console says in place of a plugin's page, and what it offers. */
export interface PluginUnavailable {
  title: string
  detail: string
  /**
   * `review` shows the update that waits, to approve it in place; `manage`
   * leads to Settings > Plugins; `ask` offers neither, because the reader
   * cannot change plugins.
   */
  action: 'review' | 'manage' | 'ask'
}

/**
 * What to tell the reader of a plugin page that Temps answered with a
 * problem. An administrator is told the plugin's state and given the way out
 * of it; anyone else is told who can fix it, since no setting is theirs.
 */
export function pluginUnavailable(
  problem: PluginFrameProblem,
  service: ServicePluginResponse | undefined,
  canManage: boolean
): PluginUnavailable {
  if (!canManage) {
    return {
      title: problem.title,
      detail: `${problem.detail.replace(/\.$/, '')}. Ask an administrator to fix this in Settings > Plugins.`,
      action: 'ask',
    }
  }
  if (!service || service.state === 'running') {
    return { ...problem, action: 'manage' }
  }
  const { label, detail } = servicePluginSummary(service)
  return {
    title: label,
    detail,
    action: service.pending_update ? 'review' : 'manage',
  }
}
