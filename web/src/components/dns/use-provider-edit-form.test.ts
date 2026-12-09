// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { act, renderHook } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { useProviderEditForm } from './use-provider-edit-form'

installBrowserWindow()

const provider = {
  name: 'Cloudflare (example)',
  description: null,
  is_active: true,
  record_scope: [] as string[],
}

test('a refetch while the dialog is open keeps the scope being typed', () => {
  const { result, rerender } = renderHook(
    ({ current, editing }) => useProviderEditForm(current, editing),
    { initialProps: { current: provider, editing: false } }
  )
  expect(result.current.getValues('name')).toBe('Cloudflare (example)')

  rerender({ current: provider, editing: true })
  act(() => {
    result.current.setValue('record_scope', 'apps.example.com', {
      shouldDirty: true,
    })
  })
  // Window focus refetches the provider: a new object, same record.
  rerender({ current: { ...provider }, editing: true })

  expect(result.current.getValues('record_scope')).toBe('apps.example.com')
})

test('closing the dialog takes the provider as it is now, dropping the draft', () => {
  const { result, rerender } = renderHook(
    ({ current, editing }) => useProviderEditForm(current, editing),
    { initialProps: { current: provider, editing: true } }
  )
  act(() => {
    result.current.setValue('record_scope', 'draft.example.com')
  })

  rerender({
    current: { ...provider, record_scope: ['apps.example.com'] },
    editing: false,
  })

  expect(result.current.getValues('record_scope')).toBe('apps.example.com')
})
