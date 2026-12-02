// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { render } from '@testing-library/react'
import { CloudSuppliedUrlNote } from './CloudSuppliedUrlNote'

const supplied = 'https://plane.console.example.com'

test('a value Temps Cloud supplied says so', () => {
  const view = render(
    <CloudSuppliedUrlNote current={supplied} supplied={supplied} />
  )
  expect(view.getByText(/Managed by Temps Cloud/)).toBeTruthy()
})

test("the operator's own value says how to go back", () => {
  const view = render(
    <CloudSuppliedUrlNote
      current="https://temps.example.org"
      supplied={supplied}
    />
  )
  expect(view.getByText(/You set this yourself/)).toBeTruthy()
})

test.each([null, '', '  '])(
  'a cleared value (%p) says it comes back',
  (current) => {
    const view = render(
      <CloudSuppliedUrlNote current={current} supplied={supplied} />
    )
    expect(view.getByText(/^Not set/)).toBeTruthy()
  }
)

test('a self-hosted instance says nothing', () => {
  const view = render(
    <CloudSuppliedUrlNote current="https://temps.example.org" supplied={null} />
  )
  expect(view.container.textContent).toBe('')
})
