// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { Check, CornerDownLeft } from 'lucide-react'
import {
  Command,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
  CommandSeparator,
} from '@temps-sdk/ui'
import { cn } from '../lib/cn'
import { matchFields, matchShortcuts } from './filter-match'
import type {
  AnyFilterValue,
  FilterField,
  FilterOptionSource,
  FilterSchema,
} from './types'

export type FilterFieldListProps = {
  schema: FilterSchema
  values: Record<string, unknown>
  /** Fields that cannot be used yet, with the reason shown under them. */
  disabledFields?: Partial<Record<string, string>>
  /** The page's options per field; value shortcuts offer the same ones. */
  optionSources?: Partial<Record<string, FilterOptionSource>>
  onPickField: (field: FilterField) => void
  onApplyShortcut: (field: FilterField, value: AnyFilterValue) => void
  autoFocus?: boolean
  className?: string
}

/**
 * Every field under its group heading, with a type-ahead that also offers
 * finished filters for matching values. One filter function decides what is
 * listed (`shouldFilter` is off), so the fields and the shortcuts agree.
 */
export function FilterFieldList({
  schema,
  values,
  disabledFields = {},
  optionSources,
  onPickField,
  onApplyShortcut,
  autoFocus = true,
  className,
}: FilterFieldListProps) {
  const [query, setQuery] = useState('')
  const fields = matchFields(schema, query)
  const shortcuts = matchShortcuts(schema, query, disabledFields, optionSources)

  return (
    <Command
      label="Add a filter"
      shouldFilter={false}
      loop
      className={cn('[&_[cmdk-group-heading]]:text-xs', className)}
    >
      <CommandInput
        autoFocus={autoFocus}
        placeholder="Filter by…"
        value={query}
        onValueChange={setQuery}
      />
      <CommandList className="max-h-80">
        <CommandEmpty>No matching fields.</CommandEmpty>
        {schema.groups.map((group) => {
          const inGroup = fields.filter((field) => field.group === group)
          if (inGroup.length === 0) return null
          return (
            <CommandGroup key={group} heading={group}>
              {inGroup.map((field) => {
                const reason = disabledFields[field.id]
                const active = values[field.id] !== undefined
                return (
                  <CommandItem
                    key={field.id}
                    value={`field\u0000${field.id}`}
                    disabled={!!reason}
                    onSelect={() => onPickField(field)}
                    className="gap-2"
                  >
                    <span className="flex min-w-0 flex-col">
                      <span className="truncate">{field.label}</span>
                      {reason ? (
                        <span className="truncate text-xs text-muted-foreground">
                          {reason}
                        </span>
                      ) : null}
                    </span>
                    {active ? (
                      <span className="ms-auto flex shrink-0 items-center">
                        <Check className="size-4" aria-hidden="true" />
                        <span className="sr-only">Active</span>
                      </span>
                    ) : null}
                  </CommandItem>
                )
              })}
            </CommandGroup>
          )
        })}
        {shortcuts.length > 0 ? (
          <>
            <CommandSeparator />
            <CommandGroup heading="Suggestions">
              {shortcuts.map(({ field, option }) => {
                const label = option.label ?? option.value
                return (
                  <CommandItem
                    key={`${field.id}\u0000${option.value}`}
                    value={`value\u0000${field.id}\u0000${option.value}`}
                    onSelect={() => {
                      const current = values[field.id]
                      const value =
                        field.kind === 'enum' && field.multiple
                          ? [
                              ...(Array.isArray(current) ? current : []),
                              option.value,
                            ]
                          : option.value
                      onApplyShortcut(field, value)
                    }}
                    className="gap-2"
                  >
                    {option.icon ? (
                      <span
                        className="flex shrink-0 items-center"
                        aria-hidden="true"
                      >
                        {option.icon}
                      </span>
                    ) : null}
                    <span className="min-w-0 truncate">
                      <span className="text-muted-foreground">
                        {field.label}:
                      </span>{' '}
                      <span className="font-medium">{label}</span>
                    </span>
                    <CornerDownLeft
                      className="ms-auto size-3.5 shrink-0 text-muted-foreground"
                      aria-hidden="true"
                    />
                  </CommandItem>
                )
              })}
            </CommandGroup>
          </>
        ) : null}
      </CommandList>
    </Command>
  )
}
