// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, it } from 'bun:test'
import {
  browserSelection,
  containerPathLevel,
  findTreeNode,
  isExpectedNavigationRejection,
  resolveNodeListing,
  switchFilterDraft,
  type FilterDraft,
  type PathNode,
} from './service-data-browser-tree'

// PostgreSQL: databases hold schemas, schemas hold tables.
const POSTGRES_LEVELS = {
  1: { can_list_containers: true, can_list_entities: false },
  2: { can_list_containers: false, can_list_entities: true },
} as const

describe('resolveNodeListing', () => {
  it('uses the capabilities the backend recorded on the node', () => {
    const schema = { canContainContainers: false, canContainEntities: true }

    expect(resolveNodeListing(schema, POSTGRES_LEVELS[1])).toEqual({
      listContainers: false,
      listEntities: true,
    })
  })

  it('does not request child containers for a schema missing from a stale snapshot', () => {
    // The node was not found (state captured before its parent loaded), so
    // the path's hierarchy level decides: level 2 = schema = tables only.
    const level = containerPathLevel('appdb/pg_catalog')

    expect(level).toBe(2)
    expect(resolveNodeListing(null, POSTGRES_LEVELS[2])).toEqual({
      listContainers: false,
      listEntities: true,
    })
  })

  it('still lists schemas for a database node', () => {
    expect(resolveNodeListing(null, POSTGRES_LEVELS[1])).toEqual({
      listContainers: true,
      listEntities: false,
    })
  })

  it('lets a partial node fall back per capability', () => {
    expect(
      resolveNodeListing({ canContainEntities: true }, POSTGRES_LEVELS[1])
    ).toEqual({ listContainers: true, listEntities: true })
  })
})

describe('findTreeNode', () => {
  const tree: PathNode[] = [
    {
      path: 'appdb',
      children: [
        { path: 'appdb/public', children: [] },
        { path: 'appdb/audit' },
      ],
    },
  ]

  it('finds nested nodes by full path', () => {
    expect(findTreeNode(tree, 'appdb/public')?.path).toBe('appdb/public')
  })

  it('returns null when the path is not in the tree', () => {
    expect(findTreeNode(tree, 'appdb/missing')).toBeNull()
  })
})

describe('isExpectedNavigationRejection', () => {
  it('treats a 400 problem as an expected answer', () => {
    expect(isExpectedNavigationRejection({ status: 400, detail: 'x' })).toBe(
      true
    )
  })

  it('does not hide server errors or non-objects', () => {
    expect(isExpectedNavigationRejection({ status: 500 })).toBe(false)
    expect(isExpectedNavigationRejection('boom')).toBe(false)
    expect(isExpectedNavigationRejection(null)).toBe(false)
  })
})

describe('browserSelection', () => {
  it('clears stale filters, sorting and page when merging into an active tab', () => {
    const previous = {
      path: 'app/public',
      entity: 'users',
      filter: { active: true },
      sortField: 'email',
      sortOrder: 'desc',
      page: 4,
    }
    for (const entity of ['orders', undefined]) {
      const selection = browserSelection('app/archive', entity)
      expect({ ...previous, ...selection.tab }).toEqual({
        path: 'app/archive',
        entity,
        filter: undefined,
        sortField: undefined,
        sortOrder: undefined,
        page: 1,
      })
      expect(selection.filterInput).toBe('')
      expect(selection.filterFormData).toEqual({})
    }
  })

  it('restores only the destination tab’s explicit query and form state', () => {
    const saved = browserSelection('app', 'users', {
      filter: { active: true },
      sortField: 'name',
      sortOrder: 'desc',
      page: 3,
    })
    expect(saved.filterFormData).toEqual({ active: true })
    expect(saved.tab.page).toBe(3)
    expect(saved.tab.sortOrder).toBe('desc')
    const text = browserSelection('app', 'orders', { filter: 'pending' })
    expect(text.filterInput).toBe('pending')
    expect(text.filterFormData).toEqual({})
  })
})

describe('filter drafts', () => {
  it('restores an unapplied MariaDB logic choice in its own tab', () => {
    const drafts = new Map<string, FilterDraft>()
    const form = { filterInput: '', filterFormData: { logic: 'or' } }
    expect(switchFilterDraft(drafts, 'a', 'b', form)).toBeUndefined()

    const text = { filterInput: 'pending', filterFormData: {} }
    const draft = switchFilterDraft(drafts, 'b', 'a', text)
    const restored = browserSelection('app', 'users', undefined, draft)
    expect(restored.filterFormData).toEqual({ logic: 'or' })
    expect(restored.filterInput).toBe('')
    expect(restored.tab.filter).toBeUndefined()
    expect(restored.tab).toEqual(browserSelection('app', 'users').tab)

    // A different tree target must discard the old form on the next switch.
    const { filterInput, filterFormData } = browserSelection('app', 'orders')
    const other = switchFilterDraft(drafts, 'a', 'b', {
      filterInput,
      filterFormData,
    })
    expect(other).toEqual(text)
    const orders = switchFilterDraft(drafts, 'b', 'a', text)
    expect(orders?.filterFormData).toEqual({})
  })

  it('keeps an empty edit over an applied filter when closing a tab', () => {
    const drafts = new Map<string, FilterDraft>()
    const cleared = { filterInput: '', filterFormData: {} }
    switchFilterDraft(drafts, 'a', 'b', cleared)
    const draft = switchFilterDraft(drafts, 'b', 'a')
    const saved = { filter: 'pending' }
    const restored = browserSelection('app', 'orders', saved, draft)
    expect(restored.filterInput).toBe('')
    expect(restored.tab.filter).toBe('pending')
    expect(drafts.size).toBe(0)
  })
})
