// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getErrorEventBySdkId, listErrorGroups } from '@/api/client/sdk.gen'
import {
  lookupFailedMessage,
  lookupOutcome,
  matchShortId,
  type SearchShortcut,
  type ShortcutTarget,
} from './search-shortcut'

/**
 * Looks a pasted event ID or short ID up across every status and time range
 * and answers with the page it opens. A refused or failed lookup never reads
 * as "not found".
 */
export async function resolveShortcut(
  project: { id: number; slug: string },
  shortcut: SearchShortcut
): Promise<ShortcutTarget> {
  if (shortcut.kind === 'event') {
    const found = lookupOutcome(
      await getErrorEventBySdkId({
        path: { project_id: project.id, event_id: shortcut.eventId },
      }),
      (data) => data
    )
    if (found.kind === 'found') {
      return {
        kind: 'found',
        href: `/projects/${project.slug}/errors/${found.value.group.id}/event/${found.value.event.id}`,
      }
    }
    return found.kind === 'missing'
      ? {
          kind: 'missing',
          message: `No event ${shortcut.eventId} in this project`,
        }
      : { kind: 'failed', message: lookupFailedMessage(found.status) }
  }
  const found = lookupOutcome(
    await listErrorGroups({
      path: { project_id: project.id },
      query: { search: shortcut.value, page_size: 5 },
    }),
    (data) => matchShortId(data.data, shortcut.value)
  )
  if (found.kind === 'found') {
    return {
      kind: 'found',
      href: `/projects/${project.slug}/errors/${found.value.id}`,
    }
  }
  return found.kind === 'missing'
    ? {
        kind: 'missing',
        message: `No issue ${shortcut.value} in this service`,
      }
    : { kind: 'failed', message: lookupFailedMessage(found.status) }
}
