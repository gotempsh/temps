// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Check } from 'lucide-react'
import { cn } from '../../lib/cn'
import type { BooleanField } from '../types'
import { RemoveFilterRow, type EditorProps } from './shared'

/**
 * The two sides of a yes/no field, each by its own label. Each is an action
 * that applies at once and closes, so they are buttons (`aria-pressed` marks
 * the current side), not a radio group that would need arrow-key focus.
 */
export function BooleanEditor({
  field,
  value,
  onChange,
  onDone,
}: EditorProps<BooleanField>) {
  const sides = [
    { value: true, label: field.trueLabel },
    { value: false, label: field.falseLabel },
  ]
  return (
    <div>
      <div role="group" aria-label={field.label} className="p-1">
        {sides.map((side) => {
          const checked = value === side.value
          return (
            <button
              key={String(side.value)}
              type="button"
              aria-pressed={checked}
              className="flex w-full items-center gap-2 rounded-sm px-2 py-1.5 text-left text-sm hover:bg-accent focus-visible:bg-accent focus-visible:outline-none"
              onClick={() => {
                onChange(side.value)
                onDone()
              }}
            >
              <Check
                className={cn(
                  'size-4 shrink-0',
                  checked ? 'opacity-100' : 'opacity-0'
                )}
                aria-hidden="true"
              />
              {side.label}
            </button>
          )
        })}
      </div>
      {value !== undefined ? (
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
