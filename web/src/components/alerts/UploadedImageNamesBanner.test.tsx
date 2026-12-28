// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient } from '@tanstack/react-query'
import { cleanup, fireEvent } from '@testing-library/react'
import { listUploadedImageNamesQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { installBrowserWindow } from '@/test/dom'
import { away, done, showWithImageNames } from '@/test/uploaded-image-names'
import { UploadedImageNamesBanner } from './UploadedImageNamesBanner'

installBrowserWindow()
afterEach(() => {
  cleanup()
  localStorage.clear()
})

test('tells an administrator how many names went and links the list', () => {
  const view = showWithImageNames(<UploadedImageNamesBanner />, [done, away])
  const text = view.getByRole('status').textContent
  expect(text).toContain('Temps removed 3 names from uploaded images')
  expect(text).toContain('kept 1 that may be in use')
  expect(
    view.getByRole('link', { name: 'Show names' }).getAttribute('href')
  ).toBe('/monitoring/server#uploaded-image-names')
})

test('is not shown to members, nor when no name was removed', () => {
  expect(
    showWithImageNames(
      <UploadedImageNamesBanner />,
      [done],
      'user'
    ).queryByRole('status')
  ).toBeNull()
  cleanup()
  expect(
    showWithImageNames(<UploadedImageNamesBanner />, [
      away,
      { ...done, removed_count: 0, removed: [] },
    ]).queryByRole('status')
  ).toBeNull()
})

test('stays dismissed until more names are removed', () => {
  let view = showWithImageNames(<UploadedImageNamesBanner />, [done])
  fireEvent.click(
    view.getByRole('button', { name: 'Dismiss uploaded image notice' })
  )
  expect(view.queryByRole('status')).toBeNull()
  view.unmount()
  view = showWithImageNames(<UploadedImageNamesBanner />, [done])
  expect(view.queryByRole('status')).toBeNull()
  view.unmount()
  view = showWithImageNames(<UploadedImageNamesBanner />, [
    done,
    { ...away, removed_count: 1 },
  ])
  expect(view.getByRole('status').textContent).toContain('4 names')
})

test('a console left open asks again for names removed since', async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  const view = showWithImageNames(
    <UploadedImageNamesBanner />,
    [],
    'admin',
    client
  )
  expect(view.queryByRole('status')).toBeNull()
  const intervals = client
    .getQueryCache()
    .findAll({ queryKey: listUploadedImageNamesQueryKey() })
    .flatMap((query) => query.observers)
    .map((observer) => observer.options.refetchInterval)
  expect(intervals).toEqual([300_000])

  client.setQueryData(listUploadedImageNamesQueryKey(), { servers: [done] })
  const notice = await view.findByRole('status')
  expect(notice.textContent).toContain('3 names')
  view.unmount()
  client.clear()
})
