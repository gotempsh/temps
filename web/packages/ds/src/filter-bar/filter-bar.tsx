// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { ChevronLeft, ChevronRight, ListFilter, Search, X } from 'lucide-react'
import { useLocation, useNavigationType } from 'react-router'
import {
  Button,
  Input,
  Popover,
  PopoverContent,
  PopoverTrigger,
  Sheet,
  SheetClose,
  SheetContent,
  SheetDescription,
  SheetTitle,
  useIsMobile,
} from '@temps-sdk/ui'
import { cn } from '../lib/cn'
import { sameValue } from './codec'
import { FieldEditor } from './editors/field-editor'
import {
  PendingEditContext,
  usePendingEditSlot,
} from './editors/use-debounced-commit'
import { FilterChip } from './filter-chip'
import { FilterFieldList } from './filter-menu'
import type {
  ActiveFilter,
  AnyFilterValue,
  FilterField,
  FilterOptionSource,
  FilterSchema,
} from './types'
import { describeFilters, type FilterState } from './use-filter-state'

/** On a phone, chips past this many fold into "+N more", which opens the sheet. */
export const MOBILE_CHIP_LIMIT = 3

export type FilterBarProps<Fields extends readonly FilterField[]> = {
  schema: FilterSchema<Fields>
  state: FilterState<Fields>
  /** Plural noun of the rows: "requests", "visitors". */
  noun: string
  /** Options a page's own queries provide, keyed by field id. */
  optionSources?: Partial<Record<string, FilterOptionSource>>
  /** Called when a field's editor opens, so a page can start its options query. */
  onOpenField?: (id: Fields[number]['id']) => void
  /** Fields that cannot be used yet, with the reason ("Choose a service first"). */
  disabledFields?: Partial<Record<Fields[number]['id'], string>>
  /** `FilterChip`s for predicates the schema does not describe (dynamic keys). */
  customChips?: ReactNode
  /** The page's own `TimeRangeFilter` or `DateTimeRange`. */
  timeRange?: ReactNode
  /** The page's own trailing controls: the column picker. */
  trailing?: ReactNode
  className?: string
}

function rowValue({ field, text }: ActiveFilter) {
  // "Path is /api" as a row under the label "Path": the value side is "is /api".
  if (text.prefix.startsWith(field.label)) {
    const rest = text.prefix.slice(field.label.length).replace(/^:/, '').trim()
    return rest ? `${rest} ${text.value}` : text.value
  }
  return text.value
}

/**
 * The filter row of a list, log or table page: search, "Filter" (when there
 * is a field the search box does not cover), up to three
 * presets, then the time range and the page's own controls; under it one
 * removable chip per active filter and "Clear all". Every change applies at
 * once, through the URL. On a phone the menu and editors open in a bottom
 * sheet behind one "Filters" button.
 */
export function FilterBar<Fields extends readonly FilterField[]>({
  schema,
  state,
  noun,
  optionSources = {},
  onOpenField,
  disabledFields = {},
  customChips,
  timeRange,
  trailing,
  className,
}: FilterBarProps<Fields>) {
  const isMobile = useIsMobile()
  const values = state.values as Record<string, unknown>
  const disabled = disabledFields as Partial<Record<string, string>>
  const { active } = describeFilters(schema, values, optionSources)
  const chips = active.filter(({ shownBy }) => shownBy === 'chip')
  // A list whose only filter is its search has nothing to add from a menu:
  // the one entry would be the search box over again.
  const hasMenu = schema.fields.some(
    (field) =>
      schema.search?.field !== field.id ||
      field.kind !== 'text' ||
      Object.keys(field.operators).length > 1
  )

  const [addOpen, setAddOpen] = useState(false)
  const [addField, setAddField] = useState<string | null>(null)
  const [chipOpen, setChipOpen] = useState<string | null>(null)
  const [sheetOpen, setSheetOpen] = useState(false)
  const [sheetField, setSheetField] = useState<string | null>(null)

  const rowRef = useRef<HTMLDivElement>(null)
  const addRef = useRef<HTMLButtonElement>(null)
  const searchRef = useRef<HTMLInputElement>(null)
  // After a chip is removed, focus moves to the chip that took its place, or
  // to "Filter" when none is left.
  const focusAfterRemove = useRef<string | null>(null)
  const chipIds = chips.map(({ field }) => field.id).join('\u0000')
  useEffect(() => {
    const target = focusAfterRemove.current
    if (target === null) return
    focusAfterRemove.current = null
    const chip = target
      ? rowRef.current?.querySelector<HTMLElement>(
          `[data-filter-chip="${target}"] button`
        )
      : null
    ;(chip ?? addRef.current)?.focus()
  }, [chipIds])

  // "/" focuses the search box, as an accelerator only.
  const hasSearch = !!schema.search
  useEffect(() => {
    if (!hasSearch) return
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== '/' || event.metaKey || event.ctrlKey || event.altKey)
        return
      const target = event.target as HTMLElement | null
      if (
        target &&
        (target.isContentEditable ||
          ['INPUT', 'TEXTAREA', 'SELECT'].includes(target.tagName))
      )
        return
      event.preventDefault()
      searchRef.current?.focus()
    }
    document.addEventListener('keydown', onKey)
    return () => document.removeEventListener('keydown', onKey)
  }, [hasSearch])

  // The open editor's typed-but-unapplied value. Dismissing the editor applies
  // it; removing or clearing the filter drops it, so a late write cannot bring
  // a removed filter back.
  const pendingEdit = usePendingEditSlot()
  const finishEdit = pendingEdit.flush
  const dropEdit = pendingEdit.cancel
  // Back and Forward abandon a typed value: the page shows the entry being
  // restored. A layout effect, so the value is dropped before the editor the
  // restored URL no longer has unmounts and would apply it.
  const { key: locationKey } = useLocation()
  const navigationType = useNavigationType()
  useLayoutEffect(() => {
    if (navigationType === 'POP') dropEdit()
  }, [locationKey, navigationType, dropEdit])
  // An open editor's draft starts from the restored value too: each Back or
  // Forward remounts it. Counted while rendering, so the editor never shows
  // the abandoned draft; the bar's own writes (push, replace) keep it mounted.
  const [history, setHistory] = useState({ key: locationKey, restores: 0 })
  if (history.key !== locationKey) {
    setHistory({
      key: locationKey,
      restores: history.restores + (navigationType === 'POP' ? 1 : 0),
    })
  }

  const openEditor = (id: string) => onOpenField?.(id as Fields[number]['id'])
  const set = (id: string, value: AnyFilterValue | undefined) =>
    state.set(id as Fields[number]['id'], value)

  const remove = (id: string) => {
    const index = chips.findIndex(({ field }) => field.id === id)
    focusAfterRemove.current = chips[index + 1]?.field.id ?? ''
    dropEdit()
    setChipOpen(null)
    set(id, undefined)
  }
  const clearAll = () => {
    focusAfterRemove.current = ''
    dropEdit()
    state.clear()
  }

  const pickFromList = (field: FilterField, where: 'add' | 'sheet') => {
    if (field.kind === 'flag') {
      set(field.id, true)
      if (where === 'add') setAddOpen(false)
      return
    }
    openEditor(field.id)
    if (where === 'add') setAddField(field.id)
    else setSheetField(field.id)
  }

  const editor = (id: string, onDone: () => void, onBack?: () => void) => {
    const field = schema.byId.get(id)
    if (!field) return null
    return (
      <div>
        {field.kind === 'enum' || field.kind === 'boolean' ? (
          <p className="px-3 pt-2 text-xs font-medium text-muted-foreground">
            {field.label}
          </p>
        ) : null}
        <PendingEditContext.Provider value={pendingEdit}>
          <FieldEditor
            key={`${id}:${history.restores}`}
            field={field}
            value={values[id] as AnyFilterValue | undefined}
            onChange={(value) => set(id, value)}
            onDone={onDone}
            onBack={onBack}
            source={optionSources[id]}
            debounceMs={state.debounceMs}
          />
        </PendingEditContext.Provider>
      </div>
    )
  }

  const fieldList = (where: 'add' | 'sheet') => (
    <FilterFieldList
      schema={schema}
      values={values}
      disabledFields={disabled}
      optionSources={optionSources}
      autoFocus={where === 'add'}
      onPickField={(field) => pickFromList(field, where)}
      onApplyShortcut={(field, value) => {
        set(field.id, value)
        if (where === 'add') setAddOpen(false)
      }}
    />
  )

  const presets = schema.presets.map((preset) => {
    const pressed = sameValue(values[preset.field], preset.value)
    const Icon = preset.icon
    return (
      <Button
        key={preset.id}
        type="button"
        size="sm"
        variant={pressed ? 'secondary' : 'outline'}
        aria-pressed={pressed}
        title={preset.title}
        onClick={() => set(preset.field, pressed ? undefined : preset.value)}
      >
        {Icon ? <Icon aria-hidden="true" /> : null}
        {preset.label}
      </Button>
    )
  })

  const searchBox = schema.search ? (
    <div className="relative w-full sm:w-64">
      <Search
        className="pointer-events-none absolute start-2.5 top-1/2 size-4 -translate-y-1/2 text-muted-foreground"
        aria-hidden="true"
      />
      <Input
        ref={searchRef}
        type="search"
        aria-label={schema.search.placeholder.replace(/…$/, '')}
        placeholder={schema.search.placeholder}
        maxLength={schema.search.maxLength}
        value={state.searchText}
        onChange={(event) => state.setSearchText(event.target.value)}
        onKeyDown={(event) => {
          // Enter that confirms an IME composition is not a submit.
          if (event.key === 'Enter' && !event.nativeEvent.isComposing)
            state.flushSearch()
        }}
        className="h-9 ps-8"
      />
    </div>
  ) : null

  const slots =
    timeRange || trailing ? (
      <div className="flex min-w-0 flex-col gap-2 sm:ms-auto sm:flex-row sm:flex-wrap sm:items-center">
        {timeRange ? <div className="min-w-0">{timeRange}</div> : null}
        {trailing ? (
          <div className="flex flex-wrap items-center gap-2">{trailing}</div>
        ) : null}
      </div>
    ) : null

  const renderChip = (filter: ActiveFilter) => {
    const { field, text } = filter
    const editable = field.kind !== 'flag'
    const chip = (
      <FilterChip
        label={field.label}
        prefix={text.prefix}
        value={text.value}
        mono={field.mono}
        onRemove={() => remove(field.id)}
        onEdit={
          editable
            ? () => {
                openEditor(field.id)
                if (isMobile) {
                  setSheetField(field.id)
                  setSheetOpen(true)
                } else {
                  setChipOpen(field.id)
                }
              }
            : undefined
        }
        wrapBody={
          isMobile
            ? undefined
            : (body) => <PopoverTrigger asChild>{body}</PopoverTrigger>
        }
      />
    )
    return (
      <span key={field.id} data-filter-chip={field.id} className="contents">
        {editable && !isMobile ? (
          <Popover
            open={chipOpen === field.id}
            onOpenChange={(open) => {
              if (!open) finishEdit()
              setChipOpen(open ? field.id : null)
            }}
          >
            {chip}
            <PopoverContent align="start" className="w-72 p-0">
              {editor(field.id, () => setChipOpen(null))}
            </PopoverContent>
          </Popover>
        ) : (
          chip
        )}
      </span>
    )
  }

  const shownChips = isMobile ? chips.slice(0, MOBILE_CHIP_LIMIT) : chips
  const folded = chips.length - shownChips.length
  const chipRow =
    chips.length > 0 || customChips ? (
      <div
        ref={rowRef}
        role="group"
        aria-label="Active filters"
        className="flex flex-wrap items-center gap-2"
      >
        {shownChips.map(renderChip)}
        {folded > 0 ? (
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-7 px-2 text-xs"
            onClick={() => {
              setSheetField(null)
              setSheetOpen(true)
            }}
          >
            +{folded} more
          </Button>
        ) : null}
        {customChips}
        {chips.length > 0 ? (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            className="h-7 px-2 text-xs"
            onClick={clearAll}
          >
            Clear all
          </Button>
        ) : null}
      </div>
    ) : null

  const count = state.activeCount
  const liveRegion = (
    <p className="sr-only" role="status" aria-live="polite">
      {count === 0
        ? 'No filters applied'
        : `${count} ${count === 1 ? 'filter' : 'filters'} applied`}
    </p>
  )

  if (isMobile) {
    const sheetFieldLabel = sheetField
      ? schema.byId.get(sheetField)?.label
      : undefined
    return (
      <div className={cn('space-y-2', className)}>
        {searchBox}
        {hasMenu || presets.length > 0 ? (
          <div className="flex flex-wrap items-center gap-2">
            {hasMenu ? (
              <Button
                ref={addRef}
                type="button"
                variant="outline"
                size="sm"
                onClick={() => {
                  setSheetField(null)
                  setSheetOpen(true)
                }}
              >
                <ListFilter aria-hidden="true" />
                {chips.length > 0 ? `Filters · ${chips.length}` : 'Filters'}
              </Button>
            ) : null}
            {presets}
          </div>
        ) : null}
        {slots}
        {chipRow}
        {liveRegion}
        <Sheet
          open={sheetOpen}
          onOpenChange={(open) => {
            if (!open) finishEdit()
            setSheetOpen(open)
            if (!open) setSheetField(null)
          }}
        >
          <SheetContent
            side="bottom"
            className="flex max-h-[85dvh] flex-col gap-0 rounded-t-lg p-0"
          >
            <div className="flex min-h-14 items-center gap-2 border-b px-4 py-2 pe-12">
              {sheetField ? (
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  className="-ms-2"
                  onClick={() => {
                    finishEdit()
                    setSheetField(null)
                  }}
                >
                  <ChevronLeft aria-hidden="true" />
                  Back
                </Button>
              ) : null}
              <SheetTitle className="min-w-0 truncate text-base">
                {sheetFieldLabel ?? 'Filters'}
              </SheetTitle>
              <SheetDescription className="sr-only">
                Add, change or remove the filters on these {noun}.
              </SheetDescription>
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto">
              {sheetField ? (
                editor(
                  sheetField,
                  () => setSheetField(null),
                  () => setSheetField(null)
                )
              ) : (
                <>
                  {chips.length > 0 ? (
                    <ul
                      aria-label="Active filters"
                      className="divide-y border-b"
                    >
                      {chips.map((filter) => (
                        <li
                          key={filter.field.id}
                          className="flex items-center gap-1 px-2"
                        >
                          {filter.field.kind !== 'flag' ? (
                            <button
                              type="button"
                              aria-label={`Edit ${filter.field.label} filter`}
                              className="flex min-w-0 flex-1 items-center gap-2 rounded-sm px-2 py-2.5 text-start text-sm hover:bg-accent"
                              onClick={() => {
                                openEditor(filter.field.id)
                                setSheetField(filter.field.id)
                              }}
                            >
                              <span className="shrink-0 text-muted-foreground">
                                {filter.field.label}
                              </span>
                              <span
                                className={cn(
                                  'ms-auto min-w-0 truncate font-medium',
                                  filter.field.mono && 'font-mono'
                                )}
                              >
                                {rowValue(filter)}
                              </span>
                              <ChevronRight
                                className="size-4 shrink-0 text-muted-foreground"
                                aria-hidden="true"
                              />
                            </button>
                          ) : (
                            <span className="flex min-w-0 flex-1 px-2 py-2.5 text-sm font-medium">
                              {filter.text.value}
                            </span>
                          )}
                          <Button
                            type="button"
                            variant="ghost"
                            size="icon"
                            className="size-9 shrink-0"
                            aria-label={`Remove ${filter.field.label} filter`}
                            onClick={() => set(filter.field.id, undefined)}
                          >
                            <X aria-hidden="true" />
                          </Button>
                        </li>
                      ))}
                    </ul>
                  ) : null}
                  {fieldList('sheet')}
                </>
              )}
            </div>
            <div className="flex items-center justify-between gap-2 border-t p-3">
              {!sheetField && chips.length > 0 ? (
                <Button type="button" variant="ghost" onClick={clearAll}>
                  Clear all
                </Button>
              ) : (
                <span />
              )}
              <SheetClose asChild>
                <Button type="button">Done</Button>
              </SheetClose>
            </div>
          </SheetContent>
        </Sheet>
      </div>
    )
  }

  const addFieldLabel = addField ? schema.byId.get(addField)?.label : undefined
  return (
    <div className={cn('space-y-2', className)}>
      <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
        {searchBox}
        {hasMenu || presets.length > 0 ? (
          <div className="flex flex-wrap items-center gap-2">
            {hasMenu ? (
              <Popover
                open={addOpen}
                onOpenChange={(open) => {
                  if (!open) finishEdit()
                  setAddOpen(open)
                  if (!open) setAddField(null)
                }}
              >
                <PopoverTrigger asChild>
                  <Button
                    ref={addRef}
                    type="button"
                    variant="outline"
                    size="sm"
                  >
                    <ListFilter aria-hidden="true" />
                    Filter
                  </Button>
                </PopoverTrigger>
                <PopoverContent
                  align="start"
                  className="w-72 p-0"
                  aria-label={
                    addFieldLabel
                      ? `${addFieldLabel} filter`
                      : `Add a filter to these ${noun}`
                  }
                  onEscapeKeyDown={(event) => {
                    // Escape in an editor goes back to the field list first.
                    if (addField) {
                      event.preventDefault()
                      finishEdit()
                      setAddField(null)
                    }
                  }}
                >
                  {addField
                    ? editor(
                        addField,
                        () => {
                          setAddOpen(false)
                          setAddField(null)
                        },
                        () => setAddField(null)
                      )
                    : fieldList('add')}
                </PopoverContent>
              </Popover>
            ) : null}
            {presets}
          </div>
        ) : null}
        {slots}
      </div>
      {chipRow}
      {liveRegion}
    </div>
  )
}
