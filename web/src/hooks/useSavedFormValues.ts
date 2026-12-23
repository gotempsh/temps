// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect } from 'react'
import type { FieldValues, UseFormReset } from 'react-hook-form'

/**
 * Keep a form on the saved values as they change (a poll, a save in another
 * form or tab), unless it holds unsaved edits. Those stay as typed, and are
 * compared with what is saved now.
 */
export function useSavedFormValues<T extends FieldValues>(
  form: { reset: UseFormReset<T>; formState: { isDirty: boolean } },
  saved: T
) {
  const key = JSON.stringify(saved)
  useEffect(() => {
    form.reset(JSON.parse(key) as T, {
      keepFieldsRef: true,
      keepValues: form.formState.isDirty,
    })
  }, [form, key])
}
