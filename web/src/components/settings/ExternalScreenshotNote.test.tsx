// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { ExternalScreenshotNote } from './ExternalScreenshotNote'

test('the external screenshot note describes the request Temps sends, not a URL template', () => {
  const html = renderToStaticMarkup(<ExternalScreenshotNote />)
  expect(html).toContain('POST with a JSON body')
  for (const field of [
    'url',
    'width',
    'height',
    'full_page',
    'success',
    'image',
    '/health',
  ]) {
    expect(html).toContain(`<code>${field}</code>`)
  }
  expect(html).not.toContain('{url}')
})
