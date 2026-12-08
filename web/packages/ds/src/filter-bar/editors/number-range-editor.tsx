// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useId, useState, type KeyboardEvent } from 'react'
import { Input } from '@temps-sdk/ui'
import { SegmentedControl } from '../../../../../src/components/ui/segmented-control'
import { rangeReadback } from '../format'
import type { NumberRangeField, RangeValue } from '../types'
import { RemoveFilterRow, type EditorProps } from './shared'
import { useDebouncedCommit } from './use-debounced-commit'

type Units = NumberRangeField['units']

/** The largest unit every set bound is a whole multiple of: 2000 ms opens in s. */
function initialUnit(value: RangeValue | undefined, units: Units): number {
  const bounds = [value?.min, value?.max].filter(
    (n): n is number => n !== undefined && n > 0
  )
  let best = 0
  units.forEach((unit, index) => {
    if (
      bounds.length > 0 &&
      bounds.every((n) => n % unit.factor === 0) &&
      unit.factor > units[best].factor
    ) {
      best = index
    }
  })
  return best
}

function display(n: number | undefined, factor: number) {
  return n === undefined ? '' : String(Number((n / factor).toFixed(3)))
}

/** The typed number: `undefined` for an empty box, `null` for one that is not a number. */
function typedNumber(text: string): number | undefined | null {
  const trimmed = text.trim()
  if (trimmed === '') return undefined
  return /^\d+(\.\d+)?$/.test(trimmed) ? Number(trimmed) : null
}

/** A typed number in the field's base unit, which the API takes as an integer. */
function toApiUnit(typed: number, factor: number): number | null {
  const value = Math.round(typed * factor)
  return Number.isSafeInteger(value) ? value : null
}

/**
 * Minimum and maximum side by side, a unit choice when the field has several,
 * and a line reading the result back ("At least 500 ms"). A minimum above the
 * maximum is shown as an error and applies nothing.
 */
export function NumberRangeEditor({
  field,
  value,
  onChange,
  onDone,
  onBack,
  debounceMs,
}: EditorProps<NumberRangeField>) {
  const current = value as RangeValue | undefined
  const [unitIndex, setUnitIndex] = useState(() =>
    initialUnit(current, field.units)
  )
  const factor = field.units[unitIndex].factor
  const [minText, setMinText] = useState(display(current?.min, factor))
  const [maxText, setMaxText] = useState(display(current?.max, factor))
  const errorId = useId()
  const minId = useId()
  const maxId = useId()
  const commit = useDebouncedCommit(
    (next: RangeValue | undefined) => onChange(next),
    debounceMs
  )

  const resolve = (minRaw: string, maxRaw: string, unitFactor: number) => {
    const minTyped = typedNumber(minRaw)
    const maxTyped = typedNumber(maxRaw)
    if (minTyped === null || maxTyped === null)
      return { error: 'Enter a number.' }
    // Compared as typed: 1.4 and 1.3 both round to 1, which would pass.
    if (
      minTyped !== undefined &&
      maxTyped !== undefined &&
      minTyped > maxTyped
    ) {
      return { error: 'The minimum is above the maximum.' }
    }
    const min =
      minTyped === undefined ? undefined : toApiUnit(minTyped, unitFactor)
    const max =
      maxTyped === undefined ? undefined : toApiUnit(maxTyped, unitFactor)
    if (min === null || max === null) return { error: 'Enter a number.' }
    const range: RangeValue = {}
    if (min !== undefined) range.min = min
    if (max !== undefined) range.max = max
    return {
      range:
        range.min === undefined && range.max === undefined ? undefined : range,
    }
  }
  const result = resolve(minText, maxText, factor)

  const edit = (minRaw: string, maxRaw: string, unitFactor: number) => {
    const next = resolve(minRaw, maxRaw, unitFactor)
    if (next.error) commit.cancel()
    else commit.schedule(next.range)
  }
  const onKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === 'Enter') {
      if (event.nativeEvent.isComposing) return
      event.preventDefault()
      if (result.error) return
      commit.flush()
      onDone()
    } else if (
      event.key === 'Backspace' &&
      minText === '' &&
      maxText === '' &&
      onBack
    ) {
      event.preventDefault()
      commit.cancel()
      onBack()
    }
  }
  const unitLabel = field.units[unitIndex].label

  return (
    <div>
      <div className="space-y-2 p-3">
        <p className="text-sm font-medium">{field.label}</p>
        <div className="flex items-center gap-2">
          <label htmlFor={minId} className="sr-only">
            Minimum {field.label.toLowerCase()} ({unitLabel})
          </label>
          <Input
            id={minId}
            autoFocus
            inputMode="decimal"
            placeholder="Min"
            value={minText}
            aria-invalid={!!result.error || undefined}
            aria-describedby={result.error ? errorId : undefined}
            className="h-8 min-w-0"
            onChange={(event) => {
              setMinText(event.target.value)
              edit(event.target.value, maxText, factor)
            }}
            onKeyDown={onKeyDown}
          />
          <span aria-hidden="true" className="text-muted-foreground">
            –
          </span>
          <label htmlFor={maxId} className="sr-only">
            Maximum {field.label.toLowerCase()} ({unitLabel})
          </label>
          <Input
            id={maxId}
            inputMode="decimal"
            placeholder="Max"
            value={maxText}
            aria-invalid={!!result.error || undefined}
            aria-describedby={result.error ? errorId : undefined}
            className="h-8 min-w-0"
            onChange={(event) => {
              setMaxText(event.target.value)
              edit(minText, event.target.value, factor)
            }}
            onKeyDown={onKeyDown}
          />
        </div>
        {field.units.length > 1 ? (
          <SegmentedControl
            label={`${field.label} unit`}
            value={String(unitIndex)}
            onValueChange={(next) => {
              const index = Number(next)
              setUnitIndex(index)
              // The numbers typed keep their meaning in the new unit.
              edit(minText, maxText, field.units[index].factor)
            }}
            options={field.units.map((unit, index) => ({
              value: String(index),
              label: unit.label,
            }))}
          />
        ) : null}
        {result.error ? (
          <p id={errorId} role="alert" className="text-xs text-destructive">
            {result.error}
          </p>
        ) : (
          <p className="text-xs text-muted-foreground" aria-live="polite">
            {rangeReadback(result.range ?? {}, field.units)}
          </p>
        )}
      </div>
      {current ? (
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
