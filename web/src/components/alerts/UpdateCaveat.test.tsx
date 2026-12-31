// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

import { UpdateCaveat } from './UpdateCaveat'

describe('UpdateCaveat', () => {
  test('links to the documentation the server points at', () => {
    const html = renderToStaticMarkup(
      <UpdateCaveat caveat="To make them wait: https://temps.sh/docs/upgrade#keep-the-console-ports-open. Restart the proxy too." />
    )
    expect(html).toContain(
      'href="https://temps.sh/docs/upgrade#keep-the-console-ports-open"'
    )
    expect(html).toContain('</a>. Restart the proxy too.')
  })

  test('leaves any other text and address alone', () => {
    const html = renderToStaticMarkup(
      <UpdateCaveat caveat="See https://example.com/docs for 127.0.0.1:8081" />
    )
    expect(html).not.toContain('<a ')
    expect(html).toContain('See https://example.com/docs for 127.0.0.1:8081')
  })
})
