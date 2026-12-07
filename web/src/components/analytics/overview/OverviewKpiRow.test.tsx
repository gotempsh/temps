// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, test } from 'bun:test'
import { cleanup, fireEvent, render, within } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import {
  formatChange,
  kpiChange,
  type OverviewMetric,
} from '@/lib/overview-kpis'
import { installBrowserWindow } from '@/test/dom'
import { OverviewKpiRow } from './OverviewKpiRow'
import type { KpiTile } from './useOverviewKpis'

installBrowserWindow()
afterEach(cleanup)

const comparison = 'the previous 24 hours'

function count(
  id: OverviewMetric,
  label: string,
  now: number,
  before: number
): KpiTile {
  return {
    id,
    label,
    metric: id,
    display: now.toLocaleString(),
    compact: now.toLocaleString(),
    exact: now.toLocaleString(),
    change: formatChange(
      kpiChange({ current: now, previous: before }),
      comparison
    ),
  }
}

function tiles({ revenue = false } = {}): KpiTile[] {
  const list: KpiTile[] = [
    count('visitors', 'Visitors', 138, 100),
    count('sessions', 'Sessions', 200, 210),
    count('page_views', 'Page views', 900, 900),
    {
      id: 'bounce_rate',
      label: 'Bounce rate',
      display: '40%',
      compact: '40%',
      exact: '40%',
      change: formatChange(
        kpiChange({
          current: 40,
          previous: 45,
          unit: 'points',
          better: 'down',
        }),
        comparison
      ),
    },
    {
      id: 'conversion_rate',
      label: 'Conversion rate',
      display: '—',
      compact: '—',
      exact: 'No value',
      change: null,
      link: {
        text: 'Add goal',
        href: '/projects/demo/analytics/conversions/new',
        label: 'Add a conversion goal',
      },
    },
  ]
  if (revenue) {
    list.push({
      id: 'revenue',
      label: 'Revenue',
      display: '$120.00',
      compact: '$120.00',
      exact: '$120.00',
      change: null,
    })
  }
  return list
}

function renderRow(
  props: Partial<React.ComponentProps<typeof OverviewKpiRow>> = {}
) {
  const onSelect = mock((_metric: OverviewMetric) => {})
  const view = render(
    <MemoryRouter>
      <OverviewKpiRow
        tiles={tiles()}
        selected="visitors"
        onSelect={onSelect}
        chartId="chart"
        {...props}
      />
    </MemoryRouter>
  )
  return { view, onSelect }
}

function tileLabels(container: HTMLElement) {
  return [
    'Visitors',
    'Sessions',
    'Page views',
    'Bounce rate',
    'Conversion rate',
    'Revenue',
  ].filter((label) => within(container).queryByText(label))
}

test('five tiles without revenue, six with', () => {
  const { view } = renderRow()
  expect(tileLabels(view.container)).toHaveLength(5)
  cleanup()
  const withRevenue = renderRow({ tiles: tiles({ revenue: true }) })
  expect(tileLabels(withRevenue.view.container)).toHaveLength(6)
})

test('three tabs pick the chart, Visitors first', () => {
  const { view } = renderRow()
  const tabs = view.getAllByRole('tab')
  expect(tabs.map((tab) => tab.id)).toEqual([
    'overview-tab-visitors',
    'overview-tab-sessions',
    'overview-tab-page_views',
  ])
  expect(tabs[0].getAttribute('aria-selected')).toBe('true')
  expect(tabs[0].getAttribute('aria-controls')).toBe('chart')
  expect(view.getByRole('tablist', { name: 'Chart metric' })).toBeTruthy()
})

test('clicking Sessions selects it', () => {
  const { view, onSelect } = renderRow()
  fireEvent.click(view.getByRole('tab', { name: /Sessions/ }))
  expect(onSelect).toHaveBeenCalledWith('sessions')
  cleanup()
  const selected = renderRow({ selected: 'sessions' })
  expect(
    selected.view
      .getByRole('tab', { name: /Sessions/ })
      .getAttribute('aria-selected')
  ).toBe('true')
  expect(
    selected.view
      .getByRole('tab', { name: /Visitors/ })
      .getAttribute('aria-selected')
  ).toBe('false')
})

test('arrow keys move between the tabs and wrap', () => {
  const { view, onSelect } = renderRow()
  const visitors = view.getByRole('tab', { name: /Visitors/ })
  fireEvent.keyDown(visitors, { key: 'ArrowRight' })
  expect(onSelect).toHaveBeenLastCalledWith('sessions')
  fireEvent.keyDown(visitors, { key: 'ArrowLeft' })
  expect(onSelect).toHaveBeenLastCalledWith('page_views')
  fireEvent.keyDown(visitors, { key: 'End' })
  expect(onSelect).toHaveBeenLastCalledWith('page_views')
})

test('pointing at a tab previews its series', () => {
  const onPreview = mock((_metric: OverviewMetric) => {})
  const { view } = renderRow({ onPreview })
  fireEvent.pointerEnter(view.getByRole('tab', { name: /Page views/ }))
  expect(onPreview).toHaveBeenCalledWith('page_views')
})

test('bounce and conversion rates are neither buttons nor tabs', () => {
  const { view } = renderRow()
  for (const label of ['Bounce rate', 'Conversion rate']) {
    const tile = view.getByText(label)
    expect(tile.closest('button')).toBeNull()
    expect(tile.closest('[role="tab"]')).toBeNull()
  }
})

test('without a goal the conversion rate shows a dash and Add goal', () => {
  const { view } = renderRow()
  const link = view.getByRole('link', { name: 'Add a conversion goal' })
  expect(link.getAttribute('href')).toBe(
    '/projects/demo/analytics/conversions/new'
  )
  expect(link.textContent).toBe('Add goal')
})

test('a change names the period it compares with', () => {
  const { view } = renderRow()
  const visitors = view.getByRole('tab', { name: /Visitors/ })
  expect(visitors.textContent).toContain('up 38% versus the previous 24 hours')
})

test('a failed load offers one Retry', () => {
  const onRetry = mock(() => {})
  const { view } = renderRow({ error: true, onRetry })
  const retries = view.getAllByRole('button', { name: 'Retry' })
  expect(retries).toHaveLength(1)
  fireEvent.click(retries[0])
  expect(onRetry).toHaveBeenCalledTimes(1)
})
