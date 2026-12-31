// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * How often the Nodes page asks for the node list again, and for what it
 * shows next to it from the same heartbeats: a worker's host policy arrives
 * with the node, so a card that read it once would contradict the list
 * above it until the page is reloaded.
 */
export const NODE_LIST_REFRESH_MS = 30_000
