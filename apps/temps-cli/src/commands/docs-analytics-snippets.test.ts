// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { Glob } from 'bun'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'

/**
 * The tracker snippets in the docs, checked for what a reader cannot see:
 * the release npm tags `latest` ignores the cookieless option and stores ids,
 * the release the console pins reads a tag's options reliably only with
 * `defer`, and only the `temps.*.js` bundles run from a script tag.
 */
const root = join(import.meta.dir, '../../../..')
const read = (path: string) => readFileSync(join(root, path), 'utf8')

const pin = /COOKIELESS_SDK_VERSION = '([^']+)'/.exec(read('web/src/lib/cookieless-sdk.ts'))![1]!

/** The line each problem is on, and what is wrong with the snippet there. */
function problems(page: string): string[] {
  const found: string[] = []
  const report = (at: number, problem: string) =>
    found.push(`line ${page.slice(0, at).split('\n').length}: ${problem}`)

  for (const { 0: name, 1: version, index } of page.matchAll(
    /@temps-sdk\/(?:analytics-(?:browser|core)|(?:react|vue|svelte)-analytics)@([\w.-]+)/g,
  )) {
    if (version !== pin) report(index, `${name} is not the release the console pins (${pin})`)
  }

  for (const { 0: tag, index } of page.matchAll(/<script\b[^>]*@temps-sdk\/[^>]*>/g)) {
    if (!tag.includes(`@temps-sdk/analytics-browser@${pin}/dist/temps.`)) {
      report(index, `the script tag does not load dist/temps.*.js of release ${pin}`)
    }
    // The attribute names, without their values. `async` wins over `defer`
    // when a tag has both.
    const names = tag.replace(/=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)/g, '').toLowerCase().split(/[\s>/]+/)
    if (!names.includes('defer') || names.includes('async')) report(index, 'the script tag is not deferred')
  }

  for (const { 1: code, index } of page.matchAll(/^```[^\n]*\n(.*?)^```/gms)) {
    if (/<TempsAnalyticsProvider\b[^>]*\bcookieless|\bcookieless: true/.test(code!) && !code!.includes(`@${pin}`)) {
      report(index, `the cookieless snippet does not say to install release ${pin}`)
    }
  }
  return found
}

test('tracker snippets in the docs run and honour their options', async () => {
  const pages = await Array.fromAsync(new Glob('docs/**/*.mdx').scan(root))
  const texts = pages.map((page) => [page, read(page)] as const)
  // The sweep reads the pages that have such snippets.
  expect(texts.filter(([, text]) => text.includes(`/analytics-browser@${pin}/`)).length).toBeGreaterThan(1)
  expect(texts.flatMap(([page, text]) => problems(text).map((problem) => `${page} ${problem}`))).toEqual([])
})

test('a snippet that would store ids or not run is reported', () => {
  const cdn = 'https://cdn.jsdelivr.net/npm/@temps-sdk/analytics-browser'
  const tag = (src: string, mode = 'defer') => `<script ${mode}\n  src="${src}"\n  data-cookieless="true"></script>`
  expect(problems(tag(`${cdn}@${pin}/dist/temps.min.js`))).toEqual([])
  expect(problems(tag(`${cdn}/dist/temps.min.js`))).toHaveLength(1)
  expect(problems(tag(`${cdn}@latest/dist/temps.min.js`))).toHaveLength(2)
  expect(problems(tag(`${cdn}@${pin}/dist/auto.js`))).toHaveLength(1)
  expect(problems(tag(`${cdn}@${pin}/dist/temps.min.js`, ''))).toEqual(['line 1: the script tag is not deferred'])
  expect(problems(tag(`${cdn}@${pin}/dist/temps.min.js`, 'async'))).toHaveLength(1)
  expect(problems(tag(`${cdn}@${pin}/dist/temps.min.js`, 'async defer'))).toHaveLength(1)
  expect(problems(tag(`${cdn}@${pin}/dist/temps.min.js`, 'ASYNC defer'))).toHaveLength(1)
  expect(problems(tag(`${cdn}@${pin}/dist/temps.min.js`, 'class="defer"'))).toHaveLength(1)
  expect(problems(tag(`${cdn}@${pin}/dist/temps.min.js`, 'defer class="tracker async"'))).toEqual([])
  expect(problems('```tsx\n<TempsAnalyticsProvider cookieless>\n```\n')).toHaveLength(1)
  expect(problems('```ts\ninit({ cookieless: true })\n```\n')).toHaveLength(1)
})

test('every script tag attribute in the docs is one the tracker reads', () => {
  const tracker = read('sdks/node/packages/analytics-browser/src/auto.ts')
  const documented = [...read('docs/sdks/page.mdx').matchAll(/^\| `data-([a-z-]+)` \|/gm)].map((row) => row[1]!)
  expect(documented).toContain('cookieless')
  const unread = documented.filter((name) => {
    const key = name.replace(/-(.)/g, (_match, letter: string) => letter.toUpperCase())
    return !new RegExp(`\\bds\\.${key}\\b`).test(tracker)
  })
  expect(unread).toEqual([])
})
