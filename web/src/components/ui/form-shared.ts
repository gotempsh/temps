// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import * as React from 'react'
import { FieldPath, FieldValues, useFormContext } from 'react-hook-form'

export type FormFieldContextValue<
  TFieldValues extends FieldValues = FieldValues,
  TName extends FieldPath<TFieldValues> = FieldPath<TFieldValues>,
> = {
  name: TName
}

export const FormFieldContext = React.createContext<FormFieldContextValue>(
  {} as FormFieldContextValue
)

export const useFormField = () => {
  const fieldContext = React.useContext(FormFieldContext)
  const itemContext = React.useContext(FormItemContext)
  const { getFieldState, formState } = useFormContext()

  const fieldState = getFieldState(fieldContext.name, formState)

  if (!fieldContext) {
    throw new Error('useFormField should be used within <FormField>')
  }

  const { id } = itemContext

  return {
    id,
    name: fieldContext.name,
    formItemId: `${id}-form-item`,
    formDescriptionId: `${id}-form-item-description`,
    formMessageId: `${id}-form-item-message`,
    ...fieldState,
  }
}

export type FormItemContextValue = {
  id: string
}

export const FormItemContext = React.createContext<FormItemContextValue>(
  {} as FormItemContextValue
)

/** Keys of a react-hook-form error that are not a nested field's error. */
const ERROR_OWN_KEYS = new Set(['message', 'type', 'types', 'ref', 'root'])

/**
 * What a field's error says, never a bare `undefined`. A field holding an
 * object or a record (`values.<key>`) gets its children's errors, not one of
 * its own: each is named (`label(path)`, else its path) with what is wrong.
 * An error that says nothing still names the field.
 */
export function fieldErrorText(
  error: unknown,
  name: string,
  label?: (path: string) => string | undefined
): string | null {
  if (!error || typeof error !== 'object') return null
  const own = (error as { message?: unknown }).message
  if (typeof own === 'string' && own.trim()) return own
  const nested: string[] = []
  const walk = (node: object, path: string[]) => {
    for (const [key, child] of Object.entries(node)) {
      if (ERROR_OWN_KEYS.has(key) || !child || typeof child !== 'object')
        continue
      const at = [...path, key]
      const message = (child as { message?: unknown }).message
      if (typeof message === 'string' && message.trim()) {
        const joined = at.join('.')
        nested.push(`${label?.(joined) ?? joined}: ${message}`)
      } else {
        walk(child, at)
      }
    }
  }
  walk(error, [])
  if (nested.length > 0) return nested.join(' ')
  return `${label?.(name) ?? name} is not valid.`
}
