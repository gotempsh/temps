// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import * as React from 'react'

/** Where a card's "View all" goes, and what it names for screen readers. */
export interface ViewAll {
  href: string
  /** "View all channels". */
  label: string
}

export const ViewAllContext = React.createContext<
  ((viewAll: ViewAll | null) => void) | null
>(null)

/**
 * Lets a panel point its card's "View all" somewhere its own state decides
 * (a drilled-in country's regions, the UTM field picked); the tab's link
 * comes back when the panel unmounts or passes `null`.
 */
export function usePanelViewAll(viewAll: ViewAll | null) {
  const set = React.useContext(ViewAllContext)
  const href = viewAll?.href
  const label = viewAll?.label
  React.useEffect(() => {
    if (!set) return
    set(href && label ? { href, label } : null)
    return () => set(null)
  }, [set, href, label])
}
