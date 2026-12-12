// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Helpers for the service data browser tree and tabs.
 *
 * Kept out of `ServiceDataBrowser.tsx` so the rules for "what may I ask the
 * backend for when this node is expanded?" can be unit tested without
 * rendering the page.
 */

export interface BrowserSelection {
  filter?: unknown
  sortField?: string
  sortOrder?: 'asc' | 'desc'
  page?: number
}

export interface FilterDraft {
  filterInput: string
  filterFormData: Record<string, unknown>
}

/**
 * Only inactive tabs need a cached editor. Take the destination draft out of
 * the cache so changing its tree target, clearing or applying a filter cannot
 * resurrect an earlier edit. Omit the outgoing draft when closing that tab.
 */
export function switchFilterDraft(
  inactive: Map<string, FilterDraft>,
  from: string,
  to: string,
  outgoing?: FilterDraft
) {
  if (outgoing) inactive.set(from, outgoing)
  const incoming = inactive.get(to)
  inactive.delete(to)
  return incoming
}

/** A fresh selection must explicitly clear the previous tab's query fields.
 * A saved view or reopened tab may supply its own values.
 */
export function browserSelection(
  path: string,
  entity?: string,
  saved?: BrowserSelection,
  draft?: FilterDraft
) {
  const filter = saved?.filter
  return {
    tab: {
      path,
      entity: entity || undefined,
      filter,
      sortField: saved?.sortField || undefined,
      sortOrder: saved?.sortField ? (saved.sortOrder ?? 'asc') : undefined,
      page: saved?.page ?? 1,
    },
    filterInput:
      draft?.filterInput ?? (typeof filter === 'string' ? filter : ''),
    filterFormData:
      draft?.filterFormData ??
      (filter && typeof filter === 'object' && !Array.isArray(filter)
        ? { ...filter }
        : {}),
  }
}

export interface PathNode {
  path: string
  children?: PathNode[]
}

export interface NodeListingCapabilities {
  canContainContainers?: boolean
  canContainEntities?: boolean
}

/** What the explorer hierarchy says a container at one level can list. */
export interface HierarchyLevelCapabilities {
  can_list_containers: boolean
  can_list_entities: boolean
}

export interface NodeListing {
  /** Request child containers (`.../query/containers/{path}`). */
  listContainers: boolean
  /** Request entities (`.../query/containers/{path}/entities`). */
  listEntities: boolean
}

export function findTreeNode<T extends PathNode>(
  nodes: T[],
  path: string
): T | null {
  for (const node of nodes) {
    if (node.path === path) return node
    if (node.children) {
      const found = findTreeNode(node.children as T[], path)
      if (found) return found
    }
  }
  return null
}

/** 1-based hierarchy level of a container path (`db` = 1, `db/schema` = 2). */
export function containerPathLevel(path: string): number {
  return path.split('/').length
}

/**
 * Decide which child lists to request when `node` is expanded.
 *
 * Capabilities the backend recorded on the node win. When the node is not in
 * the tree snapshot the caller holds (a lookup against stale state, which is
 * how a PostgreSQL schema ended up being asked for child containers -> the
 * backend answered 4xx/5xx), fall back to the hierarchy level of the path
 * instead of assuming the node can contain everything.
 */
export function resolveNodeListing(
  node: NodeListingCapabilities | null,
  levelFallback: HierarchyLevelCapabilities
): NodeListing {
  return {
    listContainers:
      node?.canContainContainers ?? levelFallback.can_list_containers,
    listEntities: node?.canContainEntities ?? levelFallback.can_list_entities,
  }
}

/**
 * A 400 from a navigation request means "this path has nothing of that kind"
 * (e.g. child containers of a leaf container). It is an expected, recoverable
 * answer while probing the tree, not something to log as a failure.
 */
export function isExpectedNavigationRejection(error: unknown): boolean {
  if (typeof error !== 'object' || error === null) return false
  return (error as { status?: unknown }).status === 400
}
