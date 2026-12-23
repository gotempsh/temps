// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useId, useState } from 'react'
import { Input } from '@temps-sdk/ui'
import { normalizeValue } from '../codec'
import type { FilterOption, NumberField } from '../types'
import { RemoveFilterRow, type EditorProps } from './shared'
import { useDebouncedCommit } from './use-debounced-commit'

function boundsHint(field: NumberField) {
  if (field.min !== undefined && field.max !== undefined) {
    return `Enter a whole number from ${field.min} to ${field.max}.`
  }
  if (field.min !== undefined)
    return `Enter a whole number of at least ${field.min}.`
  if (field.max !== undefined)
    return `Enter a whole number of at most ${field.max}.`
  return 'Enter a whole number.'
}

function groupOptions(options: readonly FilterOption[]) {
  const groups: { heading?: string; options: FilterOption[] }[] = []
  for (const option of options) {
    const last = groups[groups.length - 1]
    if (last && last.heading === option.group) last.options.push(option)
    else groups.push({ heading: option.group, options: [option] })
  }
  return groups
}

/** A number box validated against the field's bounds, with common values under it. */
export function NumberEditor({
  field,
  value,
  onChange,
  onDone,
  onBack,
  debounceMs,
}: EditorProps<NumberField>) {
  const [text, setText] = useState(value === undefined ? '' : String(value))
  const inputId = useId()
  const errorId = useId()
  const commit = useDebouncedCommit(
    (next: number | undefined) => onChange(next),
    debounceMs
  )
  const trimmed = text.trim()
  const parsed = /^-?\d+$/.test(trimmed)
    ? (normalizeValue(field, Number(trimmed)) as number | undefined)
    : undefined
  const invalid = trimmed !== '' && parsed === undefined

  return (
    <div>
      <div className="space-y-2 p-3">
        <label htmlFor={inputId} className="block text-sm font-medium">
          {field.label}
        </label>
        <Input
          id={inputId}
          autoFocus
          inputMode="numeric"
          value={text}
          placeholder={field.placeholder}
          aria-invalid={invalid || undefined}
          aria-describedby={invalid ? errorId : undefined}
          className="h-8"
          onChange={(event) => {
            const next = event.target.value
            setText(next)
            const candidate = next.trim()
            if (candidate === '') {
              commit.schedule(undefined)
              return
            }
            const number = /^-?\d+$/.test(candidate)
              ? (normalizeValue(field, Number(candidate)) as number | undefined)
              : undefined
            // An invalid number applies nothing; the last valid value stays.
            if (number === undefined) commit.cancel()
            else commit.schedule(number)
          }}
          onKeyDown={(event) => {
            if (event.key === 'Enter') {
              if (event.nativeEvent.isComposing) return
              event.preventDefault()
              if (invalid) return
              commit.flush()
              onDone()
            } else if (event.key === 'Backspace' && text === '' && onBack) {
              event.preventDefault()
              commit.cancel()
              onBack()
            }
          }}
        />
        {invalid ? (
          <p id={errorId} className="text-xs text-destructive">
            {boundsHint(field)}
          </p>
        ) : null}
      </div>
      {field.options && field.options.length > 0 ? (
        <div className="max-h-56 overflow-y-auto border-t p-1">
          {groupOptions(field.options).map((group, index) => (
            <div
              key={group.heading ?? `group-${index}`}
              role="group"
              aria-label={group.heading}
            >
              {group.heading ? (
                <p className="px-2 pb-1 pt-2 text-xs font-medium text-muted-foreground">
                  {group.heading}
                </p>
              ) : null}
              {group.options.map((option) => (
                <button
                  key={option.value}
                  type="button"
                  className="flex w-full items-center gap-2 rounded-sm px-2 py-1.5 text-left text-sm hover:bg-accent focus-visible:bg-accent focus-visible:outline-none"
                  onClick={() => {
                    commit.cancel()
                    onChange(Number(option.value))
                    onDone()
                  }}
                >
                  <span className="font-mono tabular-nums">{option.value}</span>
                  {option.label && option.label !== option.value ? (
                    <span className="min-w-0 truncate text-muted-foreground">
                      {option.label}
                    </span>
                  ) : null}
                </button>
              ))}
            </div>
          ))}
        </div>
      ) : null}
      {value !== undefined ? (
        <RemoveFilterRow
          onRemove={() => {
            commit.cancel()
            onChange(undefined)
            onDone()
          }}
        />
      ) : null}
    </div>
  )
}
