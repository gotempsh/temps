// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { StalledSearchState } from './stalled-search-state'

// An empty first page with a cursor means the server's search budget ran out
// before a match, not that the range has no logs.
test('a stalled search says how far it got and offers to keep searching', () => {
  const html = renderToStaticMarkup(
    <StalledSearchState
      searchedBackTo="2026-11-30T11:15:00Z"
      loading={false}
      error={undefined}
      onKeepSearching={() => {}}
    />
  )
  expect(html).toContain('No matches yet')
  expect(html).toContain('Searched back to')
  expect(html).toContain('Keep searching')
  expect(html).not.toContain('No logs found')
  // The shared compact empty state, not a 400-500px placeholder of its own.
  expect(html).toContain('min-h-60')
  expect(html).not.toContain('h-[500px]')
})

test('a stalled search without a scan point still explains the stop', () => {
  const html = renderToStaticMarkup(
    <StalledSearchState
      searchedBackTo={null}
      loading={false}
      error={undefined}
      onKeepSearching={() => {}}
    />
  )
  expect(html).toContain('time limit')
})

test('a failed continuation shows the server detail and a retry', () => {
  const html = renderToStaticMarkup(
    <StalledSearchState
      searchedBackTo={null}
      loading={false}
      error="This cursor belongs to a different log search. Re-run the search."
      onKeepSearching={() => {}}
    />
  )
  expect(html).toContain('different log search')
  expect(html).toContain('Retry')
})
