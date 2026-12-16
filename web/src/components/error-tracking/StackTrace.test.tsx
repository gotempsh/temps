// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { StackTrace } from './StackTrace'

installBrowserWindow()
afterEach(cleanup)

const missing = {
  reason: 'missing_proguard_mapping',
  source_map: 'proguard 3f1c',
  detail: 'No mapping uploaded for proguard 3f1c.',
  setup_path: 'errors/setup',
}

test('frames left obfuscated say why once, with a link that fixes it', () => {
  const view = render(
    <MemoryRouter>
      <StackTrace
        projectSlug="shop"
        frames={[
          { function: 'a', filename: 'a.java', symbolication_error: missing },
          { function: 'b', filename: 'b.java', symbolication_error: missing },
          { function: 'main', filename: 'Main.java' },
        ]}
      />
    </MemoryRouter>
  )
  const notes = view.getAllByRole('note')
  expect(notes).toHaveLength(1)
  expect(notes[0].textContent).toContain(
    'No ProGuard/R8 mapping for this build'
  )
  expect(notes[0].textContent).toContain('(2 frames)')
  expect(notes[0].textContent).toContain(
    'No mapping uploaded for proguard 3f1c.'
  )
  const link = view.getByRole('link', { name: 'How to upload it' })
  expect(link.getAttribute('href')).toBe(
    '/projects/shop/errors/source-maps#proguard-mappings'
  )
  expect(
    view.getAllByLabelText('No ProGuard/R8 mapping for this build')
  ).toHaveLength(2)
})

test('a symbolicated stack shows no notice', () => {
  const view = render(
    <MemoryRouter>
      <StackTrace frames={[{ function: 'main', symbolicated: true }]} />
    </MemoryRouter>
  )
  expect(view.queryAllByRole('note')).toHaveLength(0)
})

const UUID = '3f1c2e4d-0a1b-4c2d-8e3f-112233445566'

test('a missing mapping names its UUID, copyable, and links to the upload', () => {
  const note = {
    reason: 'missing_proguard_mapping',
    source_map: `proguard:${UUID}`,
    detail: `No ProGuard mapping with UUID ${UUID} was uploaded.`,
    setup_path: 'errors/setup',
  }
  const view = render(
    <MemoryRouter>
      <StackTrace
        projectSlug="shop"
        groupId={7}
        frames={[
          { function: 'a', in_app: true, symbolication_error: note },
          { function: 'Main.run', in_app: true },
        ]}
      />
    </MemoryRouter>
  )
  const [note0] = view.getAllByRole('note')
  expect(note0.textContent).toContain('Some frames still need a mapping')
  expect(note0.textContent).toContain(UUID)
  expect(view.getByRole('button', { name: 'Copy mapping UUID' })).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Upload mapping' }).getAttribute('href')
  ).toBe(
    `/projects/shop/errors/source-maps?mapping=${UUID}&from=7#proguard-mappings`
  )
})

test('a frame R8 inlined says so', () => {
  const view = render(
    <MemoryRouter>
      <StackTrace
        frames={[
          { function: 'onCreate', filename: 'CheckoutActivity.kt' },
          { function: 'total', filename: 'Cart.kt', inlined: true },
        ]}
      />
    </MemoryRouter>
  )
  const marks = view.getAllByTitle('Inlined by R8 into the frame above')
  expect(marks).toHaveLength(1)
  expect(marks[0].textContent).toBe('inlined')
})
