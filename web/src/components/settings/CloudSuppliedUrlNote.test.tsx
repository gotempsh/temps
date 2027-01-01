// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { CloudSuppliedUrlNote } from './CloudSuppliedUrlNote'

afterEach(cleanup)

const supplied = 'https://plane.console.example.com'

test('a value Temps Cloud supplied says so', () => {
  const view = render(
    <CloudSuppliedUrlNote current={supplied} supplied={supplied} />
  )
  expect(view.getByText(/Managed by Temps Cloud/)).toBeTruthy()
})

test("the operator's own value says what the Cloud one is", () => {
  const view = render(
    <CloudSuppliedUrlNote
      current="https://temps.example.org"
      supplied={supplied}
    />
  )
  expect(
    view.getByText(new RegExp(`You set this yourself.*${supplied}`))
  ).toBeTruthy()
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

test('a preview domain is called a domain, and the local one is not a choice', () => {
  const domain = 'k3x9mw.apps.example.com'
  const note = (current: string) =>
    render(
      <CloudSuppliedUrlNote current={current} supplied={domain} noun="domain" />
    ).container.textContent
  expect(note(domain)).toContain('Save another domain')
  expect(note('localho.st')).toMatch(/^Not set/)
  expect(note('apps.example.org')).toContain(domain)
})
