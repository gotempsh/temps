// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { act, renderHook } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import {
  providerUpdateBody,
  useProviderEditForm,
} from './use-provider-edit-form'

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

test('a save that never touched the scope keeps one set in another tab meanwhile', () => {
  const { result, rerender } = renderHook(
    ({ current, editing }) => useProviderEditForm(current, editing),
    { initialProps: { current: provider, editing: false } }
  )
  rerender({ current: provider, editing: true })
  act(() => {
    result.current.setValue('name', 'Cloudflare (renamed)', {
      shouldDirty: true,
    })
  })
  // Another tab limits the provider while this dialog is open; the
  // provider query refetches with the newer scope.
  rerender({
    current: { ...provider, record_scope: ['apps.example.com'] },
    editing: true,
  })

  const body = providerUpdateBody(
    result.current.getValues(),
    result.current.formState.defaultValues?.record_scope
  )

  expect(body.name).toBe('Cloudflare (renamed)')
  expect(body.record_scope).toBeUndefined()
})

test('a scope edited in the dialog is sent, including clearing it', () => {
  const opened = { ...provider, record_scope: ['apps.example.com'] }
  const { result, rerender } = renderHook(
    ({ current, editing }) => useProviderEditForm(current, editing),
    { initialProps: { current: opened, editing: false } }
  )
  rerender({ current: opened, editing: true })
  const openedScope = result.current.formState.defaultValues?.record_scope

  act(() => {
    result.current.setValue('record_scope', 'apps.example.com, api.example.com')
  })
  expect(
    providerUpdateBody(result.current.getValues(), openedScope).record_scope
  ).toEqual(['apps.example.com', 'api.example.com'])

  act(() => {
    result.current.setValue('record_scope', '')
  })
  expect(
    providerUpdateBody(result.current.getValues(), openedScope).record_scope
  ).toEqual([])
})
