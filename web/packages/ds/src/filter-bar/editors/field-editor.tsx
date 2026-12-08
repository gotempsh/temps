// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { FilterField } from '../types'
import { BooleanEditor } from './boolean-editor'
import { EnumEditor } from './enum-editor'
import { NumberEditor } from './number-editor'
import { NumberRangeEditor } from './number-range-editor'
import type { EditorProps } from './shared'
import { TextEditor } from './text-editor'

/** The editor that fits the field's kind. Flags have none: picking one adds it. */
export function FieldEditor(props: EditorProps<FilterField>) {
  const { field } = props
  switch (field.kind) {
    case 'enum':
      return <EnumEditor {...props} field={field} />
    case 'text':
      return <TextEditor {...props} field={field} />
    case 'number':
      return <NumberEditor {...props} field={field} />
    case 'number-range':
      return <NumberRangeEditor {...props} field={field} />
    case 'boolean':
      return <BooleanEditor {...props} field={field} />
    case 'flag':
      return null
  }
}
