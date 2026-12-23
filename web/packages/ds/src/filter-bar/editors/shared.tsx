// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { X } from 'lucide-react'
import { Button } from '@temps-sdk/ui'
import type { AnyFilterValue, FilterField, FilterOptionSource } from '../types'

export type EditorProps<F extends FilterField = FilterField> = {
  field: F
  value: AnyFilterValue | undefined
  /** `undefined` removes the filter. */
  onChange: (value: AnyFilterValue | undefined) => void
  /** The editor is finished: close its popover, or go back in the sheet. */
  onDone: () => void
  /** Backspace on an empty input when the editor was opened from the field list. */
  onBack?: () => void
  source?: FilterOptionSource
  debounceMs: number
}

export function RemoveFilterRow({ onRemove }: { onRemove: () => void }) {
  return (
    <div className="border-t p-1">
      <Button
        type="button"
        variant="ghost"
        size="sm"
        className="w-full justify-start gap-2 font-normal text-muted-foreground"
        onClick={onRemove}
      >
        <X className="size-4" aria-hidden="true" />
        Remove filter
      </Button>
    </div>
  )
}
