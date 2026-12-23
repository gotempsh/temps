// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, test } from 'bun:test'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { ImportEnvDialog } from './import-env-dialog'

installBrowserWindow()
afterEach(cleanup)

type Imported = { key: string; value: string }[]

function renderDialog() {
  const onImport = mock(async (_variables: Imported) => {})
  render(<ImportEnvDialog isOpen onOpenChange={() => {}} onImport={onImport} />)
  return onImport
}

function paste(content: string) {
  const textarea = document.querySelector('textarea')
  if (!textarea) throw new Error('the dialog has no paste area')
  fireEvent.change(textarea, { target: { value: content } })
  fireEvent.click(screen.getByRole('button', { name: 'Parse content' }))
}

test('a pasted file with export lines imports the variable names without the prefix', async () => {
  const onImport = renderDialog()

  paste(
    'export API_URL=https://example.test\nexport TOKEN_X="abc"\nNPM_RC="a\nb"\n'
  )
  fireEvent.click(screen.getByRole('button', { name: 'Import 3 Variables' }))

  await waitFor(() => expect(onImport).toHaveBeenCalledTimes(1))
  expect(onImport.mock.calls[0][0]).toEqual([
    { key: 'API_URL', value: 'https://example.test' },
    { key: 'TOKEN_X', value: 'abc' },
    { key: 'NPM_RC', value: 'a\nb' },
  ])
})

test('a key set twice is listed once', async () => {
  const onImport = renderDialog()

  paste('A=1\nA=2\nB=3\n')
  fireEvent.click(screen.getByRole('button', { name: 'Import 2 Variables' }))

  await waitFor(() => expect(onImport).toHaveBeenCalledTimes(1))
  expect(onImport.mock.calls[0][0]).toEqual([
    { key: 'A', value: '1' },
    { key: 'B', value: '3' },
  ])
})

test('content that reads two ways is imported only once its source is chosen', async () => {
  const onImport = renderDialog()

  // How `temps envs vars export` writes C:\temp files\release.
  paste('DIR="C:\\temp files\\release"\n')
  expect(screen.queryByRole('button', { name: /^Import \d/ })).toBeTruthy()
  expect(
    screen.getByRole('button', { name: 'Import 0 Variables' })
  ).toHaveProperty('disabled', true)

  fireEvent.click(screen.getByRole('button', { name: 'CLI export' }))
  fireEvent.click(screen.getByRole('button', { name: 'Import 1 Variable' }))

  await waitFor(() => expect(onImport).toHaveBeenCalledTimes(1))
  expect(onImport.mock.calls[0][0]).toEqual([
    { key: 'DIR', value: 'C:\\temp files\\release' },
  ])
})
