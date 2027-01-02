// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { toast } from 'sonner'
import { activeLocale, type AreaTranslator } from '@/i18n'
import { whenText } from '@/i18n/catalogs'
import { navLabelFrom, type NavLabel } from '@/i18n/nav-labels'
import {
  areaOffForUrl,
  isAreaOn,
  type ConsoleAreas,
} from '@/lib/console-areas/areas'
import { readConsoleAreas, setAreaOn } from '@/lib/console-areas/store'

/** Say it in the console's language: the words, and the area's name. */
function announce(
  say: (t: AreaTranslator<'shell'>, label: NavLabel) => void
): void {
  const locale = activeLocale()
  whenText(locale, 'nav', (names) =>
    whenText(locale, 'shell', (t) => say(t, navLabelFrom(names)))
  )
}

/**
 * Lists the area in the menus again and says so, with the way back: the
 * reader chose to open a page, and may not have meant to keep it.
 */
export function switchAreaOn(areaId: string, title: string): void {
  // Already listed (another tab did it): nothing changed here, so there is
  // nothing of this call's to undo.
  if (isAreaOn(readConsoleAreas(), areaId)) return
  setAreaOn(areaId, true)
  announce((t, label) =>
    toast(t('areas.restored', { name: label(title) }), {
      action: {
        label: t('undo'),
        onClick: () => setAreaOn(areaId, false),
      },
    })
  )
}

/**
 * After search opened `url`: when it is a page of an area switched off,
 * offer to list the area again, where the reader now is.
 */
export function offerAreaBack(areas: ConsoleAreas, url: string): void {
  const area = areaOffForUrl(areas, url)
  if (!area) return
  announce((t, label) =>
    toast(t('areas.isOff', { name: label(area.title) }), {
      action: {
        label: t('areas.turnOn'),
        onClick: () => switchAreaOn(area.id, area.title),
      },
    })
  )
}
