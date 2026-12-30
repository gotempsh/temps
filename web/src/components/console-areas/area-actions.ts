// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { toast } from 'sonner'
import {
  areaOffForUrl,
  isAreaOn,
  type ConsoleAreas,
} from '@/lib/console-areas/areas'
import { readConsoleAreas, setAreaOn } from '@/lib/console-areas/store'

/**
 * Lists the area in the menus again and says so, with the way back: the
 * reader chose to open a page, and may not have meant to keep it.
 */
export function switchAreaOn(areaId: string, title: string): void {
  // Already listed (another tab did it): nothing changed here, so there is
  // nothing of this call's to undo.
  if (isAreaOn(readConsoleAreas(), areaId)) return
  setAreaOn(areaId, true)
  toast(`${title} is in your menus`, {
    action: { label: 'Undo', onClick: () => setAreaOn(areaId, false) },
  })
}

/**
 * After search opened `url`: when it is a page of an area switched off,
 * offer to list the area again, where the reader now is.
 */
export function offerAreaBack(areas: ConsoleAreas, url: string): void {
  const area = areaOffForUrl(areas, url)
  if (!area) return
  toast(`${area.title} is switched off in your menus`, {
    action: {
      label: 'Turn on',
      onClick: () => switchAreaOn(area.id, area.title),
    },
  })
}
