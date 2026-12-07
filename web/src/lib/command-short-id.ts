// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { parseSearchShortcut } from '@/components/error-tracking/search-shortcut'

/**
 * A short ID typed into the command palette (`SHOP-12`) names its service:
 * the prefix is the service slug in capitals. Offers opening that issue from
 * anywhere; `errors/SHOP-12` resolves it to the group.
 */
export function shortIdCommand(
  search: string,
  projects: ReadonlyArray<{ slug: string; name: string }>
): { title: string; url: string; project: string } | null {
  const shortcut = parseSearchShortcut(search)
  if (shortcut?.kind !== 'short_id') return null
  const dash = shortcut.value.lastIndexOf('-')
  const prefix = shortcut.value.slice(0, dash).toLowerCase()
  const project = projects.find((p) => p.slug.toLowerCase() === prefix)
  if (!project) return null
  return {
    title: `Open issue ${shortcut.value}`,
    url: `/projects/${project.slug}/errors/${shortcut.value}`,
    project: project.name,
  }
}
