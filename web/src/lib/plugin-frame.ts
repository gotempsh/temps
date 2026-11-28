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
 * The problem a plugin's frame loaded in place of the plugin's page.
 *
 * When a plugin is disabled, waits for an update to be approved or cannot be
 * reached, Temps answers its page with a problem document
 * (`application/problem+json`). A frame shows that as raw text, so the page
 * reads it from the loaded document and says it in the console's own words
 * instead. Any other document, the plugin's own JSON included, is left alone.
 */
export function pluginFrameProblem(
  document: Pick<Document, 'contentType' | 'body'> | null | undefined
): PluginFrameProblem | undefined {
  if (!document?.contentType.includes('problem+json')) return undefined
  try {
    const problem: unknown = JSON.parse(document.body?.textContent ?? '')
    if (typeof problem !== 'object' || problem === null) return FALLBACK
    const { title, detail } = problem as Record<string, unknown>
    return {
      title: typeof title === 'string' && title ? title : FALLBACK.title,
      detail: typeof detail === 'string' && detail ? detail : FALLBACK.detail,
    }
  } catch {
    // A browser that renders JSON with a viewer of its own leaves no JSON
    // text to read; the page is still Temps's answer, not the plugin's.
    return FALLBACK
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
