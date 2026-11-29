// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

import { ChartContainer } from './chart'

test('axis labels take the theme colour over the grey the chart library writes inline', () => {
  const html = renderToStaticMarkup(
    <ChartContainer config={{ value: { label: 'Value' } }}>
      <svg />
    </ChartContainer>
  )
  // An inline style beats a plain class, so the rule has to be important;
  // without it the labels stay dark grey on a dark background.
  expect(html).toContain(
    '[&amp;_.recharts-cartesian-axis-tick-value]:!fill-muted-foreground'
  )
})
