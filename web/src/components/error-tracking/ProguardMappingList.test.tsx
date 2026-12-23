// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProguardMappingResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ProguardMappingList } from './ProguardMappingList'

installBrowserWindow()
afterEach(cleanup)

const LIST = '/projects/3/proguard-mappings'
const UUID = '3f1c2e4d-0a1b-4c2d-8e3f-112233445566'

const mapping: ProguardMappingResponse = {
  id: 5,
  uuid: UUID,
  name: 'mapping.txt',
  size_bytes: 2 * 1024 * 1024,
  checksum: 'abc',
  created_at: '2026-12-06T10:00:00Z',
}

const page = (data: ProguardMappingResponse[]) => ({
  data,
  page: 1,
  page_size: 20,
  total_count: data.length,
  max_mappings: 100,
  max_mapping_bytes: 52_428_800,
})

function renderList(
  canDelete: boolean,
  queryClient = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  })
) {
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter>
        <ProguardMappingList
          projectId={3}
          canDelete={canDelete}
          pollMs={false}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

describe('ProguardMappingList', () => {
  test('lists each mapping with its copyable UUID, name and size', async () => {
    mockApi({ [`GET ${LIST}`]: () => jsonResponse(page([mapping])) })
    const view = renderList(true)
    expect(await view.findByText(UUID)).toBeTruthy()
    expect(view.getByText('mapping.txt')).toBeTruthy()
    expect(view.getAllByText('2.00 MiB').length).toBeGreaterThan(0)
    expect(view.getByRole('button', { name: 'Copy mapping UUID' })).toBeTruthy()
  })

  test('says what is missing when nothing was uploaded', async () => {
    mockApi({ [`GET ${LIST}`]: () => jsonResponse(page([])) })
    const view = renderList(true)
    expect(await view.findByText('No mappings uploaded yet')).toBeTruthy()
    expect(
      view.getByText(
        'Android and JVM crashes show obfuscated names until one is uploaded.'
      )
    ).toBeTruthy()
  })

  test('Delete asks first, then removes the mapping', async () => {
    let deleted = false
    mockApi({
      [`GET ${LIST}`]: () => jsonResponse(page(deleted ? [] : [mapping])),
      [`DELETE ${LIST}/5`]: () => {
        deleted = true
        return new Response(null, { status: 204 })
      },
    })
    const view = renderList(true)
    fireEvent.click(
      await view.findByRole('button', { name: `Delete mapping ${UUID}` })
    )
    expect(deleted).toBe(false)
    const dialog = await view.findByRole('alertdialog')
    const input = dialog.querySelector('input')
    if (input) fireEvent.change(input, { target: { value: UUID } })
    const confirm = [...dialog.querySelectorAll('button')].find((button) =>
      /delete/i.test(button.textContent ?? '')
    )
    fireEvent.click(confirm!)
    await waitFor(() => expect(deleted).toBe(true))
    expect(await view.findByText('No mappings uploaded yet')).toBeTruthy()
  })

  test('a reader sees no Delete', async () => {
    mockApi({ [`GET ${LIST}`]: () => jsonResponse(page([mapping])) })
    const view = renderList(false)
    await view.findByText(UUID)
    expect(
      view.queryByRole('button', { name: `Delete mapping ${UUID}` })
    ).toBeNull()
  })

  test('a failed read offers Retry, not an empty list', async () => {
    mockApi({ [`GET ${LIST}`]: () => jsonResponse({ title: 'boom' }, 500) })
    const view = renderList(true)
    expect(await view.findByText('ProGuard mappings unavailable')).toBeTruthy()
    expect(view.queryByText('No mappings uploaded yet')).toBeNull()
  })

  test('a failed refresh keeps the rows and says they are stale', async () => {
    let failing = false
    mockApi({
      [`GET ${LIST}`]: () =>
        failing
          ? jsonResponse({ title: 'Database unavailable' }, 500)
          : jsonResponse(page([mapping])),
    })
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const view = renderList(true, queryClient)
    expect(await view.findByText(UUID)).toBeTruthy()
    failing = true
    await queryClient.refetchQueries()
    expect(await view.findByText(/stale/)).toBeTruthy()
    expect(view.getByText(UUID)).toBeTruthy()
  })
})
