// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test, type Page } from '@playwright/test'

const PREVIOUS = { visitors: 0, sessions: 0, page_views: 0, bounce_rate: null }

/** The overview's numbers: this many visitors, sessions and page views. */
const summary = (count: number) => ({
  current: {
    visitors: count,
    sessions: count,
    page_views: count,
    bounce_rate: 40,
  },
  previous: PREVIOUS,
  returning_visitors: 0,
  window: { start: '2026-01-08T00:00:00Z', end: '2026-01-15T00:00:00Z' },
  previous_window: {
    start: '2026-01-01T00:00:00Z',
    end: '2026-01-08T00:00:00Z',
  },
})

async function firstProject(page: Page): Promise<{ slug: string }> {
  const { projects } = await (await page.request.get('/api/projects')).json()
  test.skip(!projects[0], 'Requires a test project')
  return projects[0]
}

const pageOverflow = (page: Page) =>
  page.evaluate(() => {
    const scroller = document.querySelector('[data-console-scroll]')
    return scroller ? scroller.scrollWidth - scroller.clientWidth : null
  })

for (const width of [320, 390, 1440]) {
  test(`project analytics keeps metrics, long paths and tabs readable at ${width}px`, async ({
    page,
  }) => {
    const project = await firstProject(page)
    const longPath =
      '/products/a-long-readable-page-name/with-many-segments-and-query-parameters'
    await page.setViewportSize({ width, height: 1000 })
    await page.route(/\/has-events(?:\?|$)/, (route) =>
      route.fulfill({ json: { has_events: true } })
    )
    await page.route(/\/analytics\/overview-summary(?:\?|$)/, (route) =>
      route.fulfill({ json: summary(1234567) })
    )
    await page.route(/\/events\/properties\/breakdown(?:\?|$)/, (route) => {
      const pages =
        new URL(route.request().url()).searchParams.get('group_by') ===
        'pathname'
      return route.fulfill({
        json: pages
          ? { items: [{ value: longPath, count: 24 }], total: 24 }
          : { items: [], total: 0 },
      })
    })
    await page.goto(`/projects/${project.slug}/analytics?filter=7days`)

    // The numbers: every one shown, none cut off, none past the screen.
    const traffic = page.getByRole('region', { name: 'Traffic', exact: true })
    const metrics = traffic.getByRole('tablist', { name: 'Chart metric' })
    await expect(metrics.getByRole('tab')).toHaveCount(3)
    await expect(metrics.locator('[title="1,234,567"]')).toHaveCount(3)
    for (const tab of await metrics.getByRole('tab').all()) {
      await expect(tab.locator('[title="1,234,567"]')).toBeVisible()
      expect(
        await tab.evaluate((el) => el.scrollWidth - el.clientWidth),
        'a metric fits its tile'
      ).toBeLessThanOrEqual(0)
    }
    const trafficBox = await traffic.boundingBox()
    expect(trafficBox!.x).toBeGreaterThanOrEqual(0)
    expect(trafficBox!.x + trafficBox!.width).toBeLessThanOrEqual(width)

    // A long path is listed, links on with the range, and fits the screen.
    const list = page.getByRole('list', { name: 'Top pages by visitors' })
    const link = list.getByRole('link', { name: longPath })
    await expect(link).toBeVisible()
    await expect(link).toHaveAttribute('href', /filter=7days/)
    const box = await list.boundingBox()
    expect(box!.x + box!.width).toBeLessThanOrEqual(width)
    expect(await pageOverflow(page)).toBe(0)

    // Both kinds of tabs move with the keyboard and with the mouse.
    await metrics.getByRole('tab', { name: 'Visitors', exact: true }).focus()
    await page.keyboard.press('ArrowRight')
    const sessions = metrics.getByRole('tab', { name: 'Sessions', exact: true })
    await expect(sessions).toHaveAttribute('aria-selected', 'true')
    await expect(sessions).toBeFocused()
    await expect(page).toHaveURL(/metric=sessions/)

    const sources = page.getByRole('tablist', { name: 'Sources', exact: true })
    await sources.getByRole('tab', { name: 'Channels', exact: true }).focus()
    await page.keyboard.press('ArrowRight')
    await expect(
      sources.getByRole('tab', { name: 'Referrers', exact: true })
    ).toHaveAttribute('aria-selected', 'true')
    await sources.getByRole('tab', { name: 'UTM', exact: true }).click()
    await expect(
      sources.getByRole('tab', { name: 'UTM', exact: true })
    ).toHaveAttribute('aria-selected', 'true')
    await expect(list).toBeVisible()
    await page.screenshot({
      path: `/tmp/temps-project-analytics-presentation-${width}.png`,
      fullPage: true,
    })
  })
}

test('analytics metric errors offer retry and recover', async ({ page }) => {
  const project = await firstProject(page)
  let fail = true
  await page.route(/\/has-events(?:\?|$)/, (route) =>
    route.fulfill({ json: { has_events: true } })
  )
  await page.route(/\/analytics\/overview-summary(?:\?|$)/, (route) =>
    fail
      ? route.fulfill({ status: 403, json: { detail: 'Metrics unavailable' } })
      : route.fulfill({ json: summary(42) })
  )
  // Every environment, from the start: otherwise the page asks again by itself
  // once it knows the environments, and recovers without the button.
  await page.goto(`/projects/${project.slug}/analytics?env=all`)
  const traffic = page.getByRole('region', { name: 'Traffic', exact: true })
  const failure = traffic
    .getByRole('alert')
    .filter({ hasText: "Couldn't load the numbers for this range." })
  await expect(failure).toBeVisible()
  fail = false
  await failure.getByRole('button', { name: 'Retry', exact: true }).click()
  await expect(
    traffic
      .getByRole('tab', { name: 'Visitors', exact: true })
      .locator('[title="42"]')
  ).toBeVisible()
  await expect(failure).toHaveCount(0)
})
