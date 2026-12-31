// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { areaOffForUrl } from '@/lib/console-areas/areas'
import { useConsoleAreas } from '@/lib/console-areas/store'

/**
 * Beside a search result that opens a page of an area the reader switched
 * off: the page is still found, and the result says why no menu lists it.
 */
export function AreaOffTag({ url }: { url: string }) {
  const area = areaOffForUrl(useConsoleAreas(), url)
  if (!area) return null
  return (
    <span
      data-area-off={area.id}
      className="shrink-0 rounded border px-1.5 py-0.5 text-[11px] leading-none text-muted-foreground"
    >
      Switched off
    </span>
  )
}
