// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useId, useState } from 'react'
import { Input } from '@temps-sdk/ui'
import { SegmentedControl } from '../../../../../src/components/ui/segmented-control'
import { cn } from '../../lib/cn'
import { OPERATOR_LABELS } from '../format'
import type { TextField, TextOperator, TextValue } from '../types'
import { RemoveFilterRow, type EditorProps } from './shared'
import { useDebouncedCommit } from './use-debounced-commit'

/** An operator choice (when the field has several) and a text box. */
export function TextEditor({
  field,
  value,
  onChange,
  onDone,
  onBack,
  debounceMs,
}: EditorProps<TextField>) {
  const operators = Object.keys(field.operators) as TextOperator[]
  const current = value as TextValue | undefined
  const [op, setOp] = useState<TextOperator>(current?.op ?? operators[0])
  const [text, setText] = useState(current?.value ?? '')
  const inputId = useId()
  const commit = useDebouncedCommit(
    (next: TextValue | undefined) => onChange(next),
    debounceMs
  )
  const valueFor = (nextOp: TextOperator, nextText: string) =>
    nextText.trim() ? { op: nextOp, value: nextText } : undefined

  return (
    <div>
      <div className="space-y-2 p-3">
        <div className="flex flex-wrap items-center gap-2">
          <label htmlFor={inputId} className="text-sm font-medium">
            {field.label}
          </label>
          {operators.length > 1 ? (
            <SegmentedControl
              label={`${field.label} match`}
              value={op}
              onValueChange={(next) => {
                setOp(next)
                // A new operator with a value already typed applies at once.
                if (text.trim()) {
                  commit.cancel()
                  onChange(valueFor(next, text))
                }
              }}
              options={operators.map((item) => ({
                value: item,
                label: OPERATOR_LABELS[item],
              }))}
            />
          ) : (
            <span className="text-sm text-muted-foreground">
              {OPERATOR_LABELS[op]}
            </span>
          )}
        </div>
        <Input
          id={inputId}
          autoFocus
          value={text}
          placeholder={field.placeholder}
          className={cn('h-8', field.mono && 'font-mono')}
          onChange={(event) => {
            setText(event.target.value)
            commit.schedule(valueFor(op, event.target.value))
          }}
          onKeyDown={(event) => {
            if (event.key === 'Enter') {
              // Enter that confirms an IME composition is not a submit.
              if (event.nativeEvent.isComposing) return
              event.preventDefault()
              commit.flush()
              onDone()
            } else if (event.key === 'Backspace' && text === '' && onBack) {
              event.preventDefault()
              commit.cancel()
              onBack()
            }
          }}
        />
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
