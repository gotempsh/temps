// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { matchPath } from 'react-router'
import { ASSISTANT_URL } from '@/lib/assistant-entry'

/**
 * The route of a plugin's own page. The router and `fillsContentBox` both
 * read it, so the layout is chosen for exactly the addresses that open a
 * plugin.
 */
export const PLUGIN_PAGE_ROUTE = '/plugins/:pluginName/*'

/**
 * Whether a page fills the console's content box exactly, edge to edge, and
 * scrolls inside itself, instead of sitting in the box's padding and
 * scrolling with it.
 *
 * The assistant does, so its composer stays in view. So does a plugin's
 * page: it is another app in a frame with a header and scrolling of its own,
 * and padding around it insets its rules from the edges and takes the room
 * from the frame.
 *
 * A plugin's page is matched the way the router matches it: in any letter
 * case, and not `/plugins/` alone, which is no plugin and shows the "not
 * found" page in the padded box.
 */
export function fillsContentBox(pathname: string): boolean {
  return (
    pathname === ASSISTANT_URL ||
    matchPath(PLUGIN_PAGE_ROUTE, pathname) !== null
  )
}
