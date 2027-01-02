// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import * as React from 'react'
import type { ProjectResponse } from '@/api/client'
import {
  getProjectOptions,
  getProjectQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { ServiceIcon } from '@/components/project/ServiceIcon'
import { Button } from '@/components/ui/button'
import {
  Command,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
} from '@/components/ui/command'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import { Skeleton } from '@/components/ui/skeleton'
import { isVerifiedNotFound } from '@/lib/read-failure'
import { cn } from '@/lib/utils'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Check, ChevronsUpDown, RefreshCw } from 'lucide-react'
import { PROJECT_OPTIONS_KEY, useProjectOptions } from './use-project-options'

interface ProjectSelectProps {
  /** Accessible name for the picker in its specific context. */
  ariaLabel?: string
  /** Selected project id, or null for the "All projects" row. */
  value: number | null
  onValueChange: (projectId: number | null) => void
  /** Show the "All projects" row. Off for pickers that require a project. */
  allowAll?: boolean
  /** Text of the `null` row and trigger, when it means more than a filter. */
  allLabel?: string
  /** Project ids to omit from the list, e.g. ones already assigned elsewhere. */
  excludeIds?: number[]
  /** When given, the only project ids to offer. */
  onlyIds?: number[]
  placeholder?: string
  disabled?: boolean
  className?: string
  /** Controls the dropdown, e.g. to open it from a call-to-action elsewhere. */
  open?: boolean
  onOpenChange?: (open: boolean) => void
}

/**
 * Searchable, refreshable project picker. Matches the project's name and slug,
 * and exposes an explicit refresh action rather than relying solely on
 * React Query's staleTime — a project created in another tab should be
 * findable here without a timed wait.
 *
 * It asks for the list when someone reaches for it, not when the page opens:
 * most visits never open it. The selected project is read on its own.
 */
export function ProjectSelect({
  ariaLabel,
  value,
  onValueChange,
  allowAll = true,
  allLabel = 'All services',
  excludeIds,
  onlyIds,
  placeholder = 'Select service…',
  disabled,
  className,
  open: openProp,
  onOpenChange,
}: ProjectSelectProps) {
  const [uncontrolledOpen, setUncontrolledOpen] = React.useState(false)
  const open = openProp ?? uncontrolledOpen
  const setOpen = (next: boolean) => {
    if (openProp === undefined) setUncontrolledOpen(next)
    if (!next) setSearch('')
    onOpenChange?.(next)
  }
  const queryClient = useQueryClient()
  // A button with role="combobox" takes no name from its content, so without
  // `ariaLabel` the picker would be an unnamed control. Fall back to the
  // visible value (e.g. "All projects") by reference.
  const valueId = React.useId()

  const [wanted, setWanted] = React.useState(false)
  const [search, setSearch] = React.useState('')
  const options = useProjectOptions({
    search,
    onlyIds,
    enabled: open || wanted,
  })

  const offered = (id: number) =>
    !excludeIds?.includes(id) && (!onlyIds || onlyIds.includes(id))
  const projects = options.projects.filter((p) => offered(p.id))

  const [picked, setPicked] = React.useState<ProjectResponse | null>(null)
  const known =
    picked?.id === value ? picked : projects.find((p) => p.id === value)
  const selectedQuery = useQuery({
    ...getProjectOptions({ path: { id: value ?? 0 } }),
    enabled: value != null && !known && offered(value),
    staleTime: 60_000,
  })
  // A project deleted since it was read is no longer a selection to show.
  const read = isVerifiedNotFound(selectedQuery.error)
    ? undefined
    : selectedQuery.data
  const selected =
    value != null && offered(value) ? (known ?? read ?? null) : null

  const projectImage = (project: NonNullable<typeof selected>) => (
    <ServiceIcon service={project} size="xs" className="mr-2" />
  )
  const handleRefresh = (e: React.MouseEvent) => {
    e.stopPropagation()
    void queryClient.invalidateQueries({
      queryKey: [PROJECT_OPTIONS_KEY],
    })
    void queryClient.invalidateQueries({ queryKey: ['service-media'] })
    if (value == null) return
    // The name on the trigger is refreshed too. What was picked stays up until
    // the answer is in.
    const selectedKey = getProjectQueryKey({ path: { id: value } })
    if (picked?.id === value)
      queryClient.setQueryData<ProjectResponse>(
        selectedKey,
        (current) => current ?? picked
      )
    setPicked(null)
    void queryClient.invalidateQueries({ queryKey: selectedKey })
  }

  // The browser's filter decides this row itself; the server knows only
  // projects. After a server search it comes below them, so that Enter takes
  // the project someone typed the name of.
  const showAll =
    allowAll &&
    (options.filterInBrowser ||
      allLabel.toLowerCase().includes(search.trim().toLowerCase()))
  const allRow = showAll && (
    <CommandGroup>
      <CommandItem
        value="all-projects"
        onSelect={() => {
          onValueChange(null)
          setOpen(false)
        }}
      >
        <Check
          className={cn(
            'mr-2 h-4 w-4 shrink-0',
            value == null ? 'opacity-100' : 'opacity-0'
          )}
        />
        <span className="truncate">{allLabel}</span>
      </CommandItem>
    </CommandGroup>
  )

  const triggerLabel =
    value == null
      ? allowAll
        ? allLabel
        : placeholder
      : (selected?.name ?? placeholder)

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <Button
          type="button"
          variant="outline"
          role="combobox"
          aria-label={ariaLabel}
          aria-labelledby={ariaLabel ? undefined : valueId}
          aria-expanded={open}
          disabled={disabled}
          // A moment before the click, so the list is often there to meet it.
          onPointerEnter={() => setWanted(true)}
          onFocus={() => setWanted(true)}
          className={cn(
            'h-10 w-full justify-between font-normal sm:w-[220px]',
            value == null && !allowAll && 'text-muted-foreground',
            className
          )}
        >
          <span className="flex min-w-0 items-center">
            {selected && projectImage(selected)}
            <span id={valueId} className="truncate">
              {triggerLabel}
            </span>
          </span>
          <ChevronsUpDown className="ml-2 h-4 w-4 shrink-0 opacity-50" />
        </Button>
      </PopoverTrigger>
      <PopoverContent
        className="w-[min(calc(100vw-2rem),300px)] min-w-[var(--radix-popover-trigger-width)] p-0"
        align="start"
      >
        <Command shouldFilter={options.filterInBrowser}>
          <div className="flex items-center border-b">
            <div className="flex-1">
              <CommandInput
                placeholder="Filter by name or slug…"
                value={search}
                onValueChange={setSearch}
                className="border-0"
              />
            </div>
            <Button
              type="button"
              variant="ghost"
              size="icon"
              className="mr-1 h-7 w-7 shrink-0"
              onClick={handleRefresh}
              disabled={options.isFetching}
              title="Refresh services"
            >
              <RefreshCw
                className={cn(
                  'h-3.5 w-3.5',
                  options.isFetching && 'animate-spin'
                )}
              />
            </Button>
          </div>
          <CommandList
            className="max-h-[320px]"
            aria-busy={options.isUpdating || undefined}
          >
            {options.isPending ||
            (options.isUpdating && projects.length === 0) ? (
              <div className="space-y-1 p-1">
                {Array.from({ length: 5 }).map((_, i) => (
                  <Skeleton key={i} className="h-8 w-full" />
                ))}
              </div>
            ) : options.isError ? (
              <div className="flex flex-col items-center gap-2 p-4 text-center text-sm text-muted-foreground">
                Failed to load services
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={handleRefresh}
                >
                  Retry
                </Button>
              </div>
            ) : (
              <>
                {!options.isUpdating && (
                  <CommandEmpty>No services found.</CommandEmpty>
                )}
                {options.filterInBrowser && allRow}
                <CommandGroup>
                  {projects.map((p) => (
                    <CommandItem
                      key={p.id}
                      value={`${p.name} ${p.slug}`}
                      onSelect={() => {
                        setPicked(p)
                        onValueChange(p.id)
                        setOpen(false)
                      }}
                    >
                      <Check
                        className={cn(
                          'mr-2 h-4 w-4 shrink-0',
                          value === p.id ? 'opacity-100' : 'opacity-0'
                        )}
                      />
                      {projectImage(p)}
                      <span className="min-w-0 flex-1 truncate">{p.name}</span>
                      <span className="shrink-0 truncate text-xs text-muted-foreground">
                        {p.slug}
                      </span>
                    </CommandItem>
                  ))}
                </CommandGroup>
                {!options.filterInBrowser && allRow}
                {options.hasMore && !options.isUpdating && (
                  <CommandGroup forceMount>
                    <CommandItem
                      forceMount
                      value="show-more"
                      onSelect={options.loadMore}
                      disabled={options.isLoadingMore}
                    >
                      <span className="flex-1">
                        {options.isLoadingMore
                          ? 'Loading…'
                          : options.loadMoreFailed
                            ? 'Could not load more. Retry'
                            : 'Show more'}
                      </span>
                      <span className="text-xs text-muted-foreground">
                        {options.loaded} of {options.total}
                      </span>
                    </CommandItem>
                  </CommandGroup>
                )}
              </>
            )}
          </CommandList>
        </Command>
      </PopoverContent>
    </Popover>
  )
}
