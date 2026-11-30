// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ASSISTANT_URL } from '@/lib/assistant-entry'

/**
 * Whether a page fills the console's content box exactly, edge to edge, and
 * scrolls inside itself, instead of sitting in the box's padding and
 * scrolling with it.
 *
 * The assistant does, so its composer stays in view. So does a plugin's
 * page: it is another app in a frame with a header and scrolling of its own,
 * and padding around it insets its rules from the edges and takes the room
 * from the frame.
 */
export function fillsContentBox(pathname: string): boolean {
  return pathname === ASSISTANT_URL || pathname.startsWith('/plugins/')
}
