// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, expectAppMounted, test } from '../fixtures'
import { getViaProxy, removeProject } from '../first-run'

/**
 * The quickest way from a fresh instance to a running app: one click on the
 * welcome page, plain-word progress, and one link that opens the app. Runs
 * with the rest of the first-run suite (.github/workflows/first-run.yml),
 * since it deploys a real container.
 */
test.describe('first run: the sample app', () => {
  test.skip(
    process.env.FIRST_RUN_UI !== '1',
    'deploys a real container; run through scripts/first-run/run-first-run.sh'
  )
  // Image pull + container start + route propagation on a cold runner.
  test.setTimeout(300_000)

  test('one click leads to a link that opens the app', async ({
    page,
    consoleErrors,
  }, testInfo) => {
    // Its name is chosen by the console: the one it adds is this test's.
    const slugs = async () => {
      const response = await page.request.get('/api/projects?per_page=100')
      const body = (await response.json()) as { projects: { slug: string }[] }
      return body.projects.map((project) => project.slug)
    }
    const before = new Set(await slugs())
    const started = Date.now()

    await page.goto('/welcome')
    await expectAppMounted(page)
    try {
      await page
        .getByRole('button', { name: 'Deploy sample app', exact: true })
        .click()

      // What it is doing, without opening a log.
      await expect(
        page.getByRole('list', { name: 'Deployment progress' })
      ).toBeVisible({ timeout: 60_000 })

      const open = page.getByRole('link', { name: 'Open app', exact: true })
      await expect(open).toBeVisible({ timeout: 240_000 })
      testInfo.annotations.push({
        type: 'time-to-success',
        description: `${((Date.now() - started) / 1000).toFixed(1)}s`,
      })

      const url = await open.getAttribute('href')
      expect(url, 'the link has an address').toBeTruthy()
      await expect
        .poll(
          async () => {
            const answer = await getViaProxy(url ?? '').catch(() => undefined)
            return answer?.status === 200 && /nginx/i.test(answer.body)
          },
          {
            message: `${url} should answer through the proxy`,
            timeout: 60_000,
            intervals: [2_000],
          }
        )
        .toBe(true)

      // And the link itself, as it is written, in a browser: the check above
      // takes only the host from it.
      const app = await page.context().newPage()
      await expect
        .poll(
          async () => {
            const answer = await app.goto(url ?? '').catch(() => null)
            return (
              answer?.status() === 200 && /nginx/i.test(await answer.text())
            )
          },
          {
            message: `${url} should open in the browser`,
            timeout: 60_000,
            intervals: [2_000],
          }
        )
        .toBe(true)
      await app.close()
      expect(consoleErrors).toEqual([])
    } finally {
      const added = (await slugs()).filter(
        (slug) => !before.has(slug) && slug.startsWith('hello-temps')
      )
      for (const slug of added) await removeProject(page, slug)
    }
  })
})
