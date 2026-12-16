// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import { InsightUnavailable } from './InsightUnavailable'

function render(node: React.ReactNode) {
  return renderToStaticMarkup(<MemoryRouter>{node}</MemoryRouter>)
}

test('a missing goal shows the example and links to add one', () => {
  const html = render(
    <InsightUnavailable
      feature="page_speed_conversion"
      projectSlug="shop"
      title="Speed and conversions"
      example="/pricing: 4.1% of fast loads sign up, 2.3% of slow ones."
      reason="The project defines no conversion goals"
    />
  )
  expect(html).toContain('No conversion goal is defined.')
  expect(html).toContain('/pricing: 4.1%')
  expect(html).toContain('href="/projects/shop/analytics/conversions"')
  expect(html).toContain('Add a goal')
})

test('an unsupported backend shows the server reason without a button', () => {
  const html = render(
    <InsightUnavailable
      feature="retention_error_split"
      projectSlug="shop"
      title="Error split"
      example="unused"
      reason="Events are stored in ClickHouse."
      supported={false}
    />
  )
  expect(html).toContain('Events are stored in ClickHouse.')
  expect(html).not.toContain('href=')
})
