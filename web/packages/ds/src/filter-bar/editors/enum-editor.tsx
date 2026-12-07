// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { Check, Plus } from 'lucide-react'
import {
  Button,
  Checkbox,
  Command,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
  Skeleton,
} from '@temps-sdk/ui'
import { cn } from '../../lib/cn'
import { compactCount } from '../format'
import type { EnumField, FilterOption } from '../types'
import { RemoveFilterRow, type EditorProps } from './shared'

function groupOptions(options: readonly FilterOption[]) {
  const groups: { heading?: string; options: FilterOption[] }[] = []
  for (const option of options) {
    const last = groups[groups.length - 1]
    if (last && last.heading === option.group) last.options.push(option)
    else groups.push({ heading: option.group, options: [option] })
  }
  return groups
}

function OptionsError({
  noun,
  onRetry,
  compact = false,
}: {
  noun: string
  onRetry?: () => void
  compact?: boolean
}) {
  return (
    <div
      role="alert"
      className={cn(
        'text-sm',
        compact
          ? 'flex items-center justify-between gap-2 border-b px-3 py-2'
          : 'space-y-2 p-3'
      )}
    >
      <p>
        {compact
          ? `Could not refresh ${noun} options.`
          : `Could not load ${noun} options.`}
      </p>
      {onRetry ? (
        <Button type="button" variant="outline" size="sm" onClick={onRetry}>
          Retry
        </Button>
      ) : null}
    </div>
  )
}

/**
 * A searchable list of a field's values, with an icon and a count per value
 * when the page has them. One value applies on click and closes; `multiple`
 * keeps the list open with a checkbox per value.
 */
export function EnumEditor({
  field,
  value,
  onChange,
  onDone,
  onBack,
  source,
}: EditorProps<EnumField>) {
  const [query, setQuery] = useState('')
  const options = source?.options ?? field.options ?? []
  const selected = Array.isArray(value)
    ? value
    : typeof value === 'string'
      ? [value]
      : []
  // A selected value that fell out of the loaded options (outside the top N)
  // is still listed, so it can be seen and cleared.
  const missing = selected.filter(
    (item) => !options.some((option) => option.value === item)
  )
  const typed = query.trim()
  const offerCustom =
    field.allowCustom &&
    typed !== '' &&
    !options.some((option) => option.value === typed) &&
    !selected.includes(typed)
  const noun = field.label.toLowerCase()

  const pick = (item: string) => {
    if (field.multiple) {
      onChange(
        selected.includes(item)
          ? selected.filter((entry) => entry !== item)
          : [...selected, item]
      )
      setQuery('')
      return
    }
    onChange(item)
    onDone()
  }

  const row = (option: FilterOption, key: string) => {
    const isSelected = selected.includes(option.value)
    const label = option.label ?? option.value
    return (
      <CommandItem
        key={key}
        value={`${key}\u0000${option.value}`}
        keywords={[label, option.value, ...(option.keywords ?? [])]}
        onSelect={() => pick(option.value)}
        className="gap-2"
      >
        {field.multiple ? (
          <Checkbox
            checked={isSelected}
            tabIndex={-1}
            aria-hidden="true"
            className="pointer-events-none"
          />
        ) : (
          <Check
            className={cn(
              'size-4 shrink-0',
              isSelected ? 'opacity-100' : 'opacity-0'
            )}
            aria-hidden="true"
          />
        )}
        {option.icon ? (
          <span className="flex shrink-0 items-center" aria-hidden="true">
            {option.icon}
          </span>
        ) : null}
        <span
          className={cn('min-w-0 truncate', field.mono && 'font-mono')}
          title={label}
        >
          {label}
        </span>
        {isSelected ? <span className="sr-only">Selected</span> : null}
        {option.count !== undefined ? (
          <span
            className="ms-auto shrink-0 text-xs tabular-nums text-muted-foreground"
            title={option.count.toLocaleString()}
          >
            {compactCount(option.count)}
          </span>
        ) : null}
      </CommandItem>
    )
  }

  return (
    <div>
      <Command label={`${field.label} values`} loop>
        <CommandInput
          autoFocus
          placeholder={`Search ${noun}…`}
          value={query}
          onValueChange={(next) => {
            setQuery(next)
            source?.onSearch?.(next.trim())
          }}
          onKeyDown={(event) => {
            if (event.key === 'Backspace' && query === '' && onBack) {
              event.preventDefault()
              onBack()
            }
          }}
        />
        <CommandList className="max-h-72">
          {source?.isLoading && options.length === 0 ? (
            <div aria-busy="true" className="space-y-1 p-2">
              <span className="sr-only">Loading {noun} options</span>
              {[0, 1, 2, 3].map((index) => (
                <Skeleton key={index} className="h-7 w-full" />
              ))}
            </div>
          ) : source?.isError && options.length === 0 ? (
            <OptionsError noun={noun} onRetry={source.onRetry} />
          ) : (
            <>
              {/* A refresh that failed keeps the options it had usable. */}
              {source?.isError ? (
                <OptionsError noun={noun} onRetry={source.onRetry} compact />
              ) : null}
              <CommandEmpty>
                {options.length === 0 && !field.allowCustom
                  ? 'No values in this range.'
                  : 'No matches.'}
              </CommandEmpty>
              {missing.length > 0 ? (
                <CommandGroup>
                  {missing.map((item) =>
                    row({ value: item }, `selected-${item}`)
                  )}
                </CommandGroup>
              ) : null}
              {groupOptions(options).map((group, index) => (
                <CommandGroup
                  key={group.heading ?? `group-${index}`}
                  heading={group.heading}
                >
                  {group.options.map((option) => row(option, option.value))}
                </CommandGroup>
              ))}
            </>
          )}
          {offerCustom && !source?.isLoading ? (
            <CommandGroup forceMount>
              <CommandItem
                forceMount
                value={`custom\u0000${typed}`}
                onSelect={() => pick(typed)}
                className="gap-2"
              >
                <Plus className="size-4 shrink-0" aria-hidden="true" />
                <span className="min-w-0 truncate">Use “{typed}”</span>
              </CommandItem>
            </CommandGroup>
          ) : null}
        </CommandList>
      </Command>
      {selected.length > 0 ? (
        <RemoveFilterRow
          onRemove={() => {
            onChange(undefined)
            onDone()
          }}
        />
      ) : null}
    </div>
  )
}
