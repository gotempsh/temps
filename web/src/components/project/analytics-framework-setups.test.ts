// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { describe, expect, test } from 'bun:test'
import { analyticsAiPrompt } from './analytics-ai-prompt'
import { sdkFrameworkSetups } from './analytics-framework-setups'

const setups = sdkFrameworkSetups('my-app')

function promptFor(setup: (typeof setups)[number], cookieless: boolean) {
  return analyticsAiPrompt({
    framework: setup,
    installCommand: 'npm install @temps-sdk/react-analytics',
    cookieless,
  })
}

/**
 * What a server-side proxy for the tracker looks like: a Next.js API route
 * or rewrite, a server-side forward, or a forwarded client address. Temps
 * keeps forwarded addresses only from its own proxy or configured ranges,
 * so behind one every visitor has the app server's address, and a
 * cookieless project merges visitors who share a browser.
 */
const SERVER_SIDE_PROXY = [
  /pages\/api\//,
  /app\/api\//,
  /rewrites\s*\(/,
  /X-Forwarded-For/i,
  /\bfetch\(/,
  /## API Route/,
]

describe('the React SDK setups the analytics wizard hands out', () => {
  test('no setup puts a server-side proxy in front of the tracker', () => {
    expect(setups.map((s) => s.id)).toContain('nextjs-pages')
    for (const setup of setups) {
      for (const cookieless of [true, false]) {
        const text = [
          setup.setupCode,
          setup.envExample ?? '',
          promptFor(setup, cookieless),
        ].join('\n')
        for (const pattern of SERVER_SIDE_PROXY) {
          expect({
            setup: setup.id,
            proxy: pattern.test(text) ? String(pattern) : null,
          }).toEqual({
            setup: setup.id,
            proxy: null,
          })
        }
      }
    }
  })

  test('every provider sends to the path Temps answers for the app', () => {
    for (const setup of setups) {
      const basePaths = [
        ...setup.setupCode.matchAll(/basePath="([^"]*)"/g),
      ].map((m) => m[1])
      // No basePath is the SDK default, `/api/_temps`.
      for (const basePath of basePaths) expect(basePath).toBe('/api/_temps')
    }
  })

  test('the hand-off prompt tells the agent not to add one', () => {
    const pages = setups.find((s) => s.id === 'nextjs-pages')
    expect(pages).toBeDefined()
    if (!pages) return
    const text = promptFor(pages, true)
    expect(text).toContain(
      'Do not add an API route, rewrite or other server-side proxy'
    )
  })
})
