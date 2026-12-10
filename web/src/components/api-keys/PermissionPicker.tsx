// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useId, useMemo, useState } from 'react'
import { ChevronRight, Search } from 'lucide-react'
import type { PermissionInfo } from '@/api/client'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { cn } from '@/lib/utils'

interface PermissionPickerProps {
  /** The permissions that may be picked, already limited to what the user holds. */
  permissions: readonly PermissionInfo[]
  selected: ReadonlySet<string>
  onChange: (next: Set<string>) => void
  /** Permissions in the catalogue the user cannot grant, for the summary line. */
  hiddenCount?: number
}

interface Group {
  category: string
  permissions: PermissionInfo[]
}

function groupByCategory(permissions: readonly PermissionInfo[]): Group[] {
  const groups = new Map<string, PermissionInfo[]>()
  for (const permission of permissions) {
    const list = groups.get(permission.category) ?? []
    list.push(permission)
    groups.set(permission.category, list)
  }
  return [...groups.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([category, list]) => ({ category, permissions: list }))
}

function matches(permission: PermissionInfo, query: string): boolean {
  return (
    permission.name.toLowerCase().includes(query) ||
    permission.description.toLowerCase().includes(query) ||
    permission.category.toLowerCase().includes(query)
  )
}

/**
 * Picks permissions from a catalogue of 100+: grouped by domain, searchable,
 * with All/None per group and a running count. Groups start collapsed unless
 * they hold a selection; a search opens every group with a match.
 */
export function PermissionPicker({
  permissions,
  selected,
  onChange,
  hiddenCount = 0,
}: PermissionPickerProps) {
  const searchId = useId()
  const [query, setQuery] = useState('')
  // Groups the user opened or closed, by category. A new search clears them,
  // so the groups it matches open.
  const [chosen, setChosen] = useState<ReadonlyMap<string, boolean>>(new Map())
  const groups = useMemo(() => groupByCategory(permissions), [permissions])
  const needle = query.trim().toLowerCase()
  const visibleGroups = needle
    ? groups
        .map((group) => ({
          ...group,
          permissions: group.permissions.filter((p) => matches(p, needle)),
        }))
        .filter((group) => group.permissions.length > 0)
    : groups

  const setMany = (names: string[], on: boolean) => {
    const next = new Set(selected)
    for (const name of names) {
      if (on) next.add(name)
      else next.delete(name)
    }
    onChange(next)
  }

  const isOpen = (group: Group) =>
    chosen.get(group.category) ??
    (needle !== '' || group.permissions.some((p) => selected.has(p.name)))

  const toggleOpen = (group: Group) =>
    setChosen(new Map(chosen).set(group.category, !isOpen(group)))

  return (
    <div className="space-y-3">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <div className="relative w-full sm:w-80">
          <Search
            aria-hidden="true"
            className="pointer-events-none absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-muted-foreground"
          />
          <label htmlFor={searchId} className="sr-only">
            Search permissions
          </label>
          <Input
            id={searchId}
            type="search"
            placeholder="Search permissions"
            value={query}
            onChange={(event) => {
              setQuery(event.target.value)
              setChosen(new Map())
            }}
            className="pl-8"
          />
        </div>
        <p
          className="text-sm text-muted-foreground"
          aria-live="polite"
          data-testid="permission-summary"
        >
          {selected.size} of {permissions.length} selected
          {hiddenCount > 0 && ` · ${hiddenCount} above your role hidden`}
        </p>
      </div>

      {visibleGroups.length === 0 ? (
        <p className="rounded-md border p-4 text-sm text-muted-foreground">
          No permissions match &ldquo;{query.trim()}&rdquo;.
        </p>
      ) : (
        <ul className="divide-y rounded-md border">
          {visibleGroups.map((group) => {
            const names = group.permissions.map((p) => p.name)
            const count = names.filter((name) => selected.has(name)).length
            const open = isOpen(group)
            return (
              <li key={group.category}>
                <div className="flex items-center gap-2 px-3 py-2">
                  <button
                    type="button"
                    aria-expanded={open}
                    onClick={() => toggleOpen(group)}
                    className="flex min-w-0 flex-1 items-center gap-2 rounded-sm text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    <ChevronRight
                      aria-hidden="true"
                      className={cn(
                        'size-4 shrink-0 transition-transform',
                        open && 'rotate-90'
                      )}
                    />
                    <span className="truncate text-sm font-medium">
                      {group.category}
                    </span>
                    <span className="shrink-0 text-xs tabular-nums text-muted-foreground">
                      {count}/{names.length}
                    </span>
                  </button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    className="h-7 px-2"
                    title={`Select every ${group.category} permission shown`}
                    aria-label={`Select all ${group.category} permissions`}
                    disabled={count === names.length}
                    onClick={() => setMany(names, true)}
                  >
                    All
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    className="h-7 px-2"
                    title={`Clear every ${group.category} permission shown`}
                    aria-label={`Clear ${group.category} permissions`}
                    disabled={count === 0}
                    onClick={() => setMany(names, false)}
                  >
                    None
                  </Button>
                </div>
                {open && (
                  <ul className="grid gap-1 border-t px-3 py-2 md:grid-cols-2">
                    {group.permissions.map((permission) => {
                      const id = `${searchId}-${permission.name}`
                      return (
                        <li
                          key={permission.name}
                          className="flex items-start gap-2 rounded-md p-1.5 hover:bg-muted/50"
                        >
                          <Checkbox
                            id={id}
                            checked={selected.has(permission.name)}
                            onCheckedChange={(checked) =>
                              setMany([permission.name], checked === true)
                            }
                          />
                          <label
                            htmlFor={id}
                            className="min-w-0 cursor-pointer"
                          >
                            <span className="block font-mono text-xs [overflow-wrap:anywhere]">
                              {permission.name}
                            </span>
                            <span className="block text-xs text-muted-foreground">
                              {permission.description}
                            </span>
                          </label>
                        </li>
                      )
                    })}
                  </ul>
                )}
              </li>
            )
          })}
        </ul>
      )}
    </div>
  )
}
