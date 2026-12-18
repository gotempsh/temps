// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { describe, expect, test } from 'bun:test'
import { analyticsAiPrompt } from './analytics-ai-prompt'
import { withCookielessTracker } from './analytics-tracker-snippets'

const SETUP = `<TempsAnalyticsProvider basePath="/api/_temps">
  {children}
</TempsAnalyticsProvider>`

function prompt(cookieless: boolean): string {
  return analyticsAiPrompt({
    framework: {
      name: 'Next.js',
      description: 'App Router',
      setupCode: withCookielessTracker(SETUP, cookieless),
    },
    installCommand: 'npm install @temps-sdk/react-analytics',
    cookieless,
  })
}

/** Every `<TempsAnalyticsProvider …>` opening tag in `text`. */
function providerTags(text: string): string[] {
  return text.match(/<TempsAnalyticsProvider\b[^>]*>/g) ?? []
}

const hasCookielessProp = (tag: string) =>
  /(^|\s)cookieless(?=[\s=>]|$)/.test(tag.slice(0, -1))

describe('the analytics hand-off prompt and identity mode', () => {
  // ADR 109 D3: an agent copying any example of a cookieless project's
  // prompt installs a tracker that stores nothing on the device.
  test('every provider example of a cookieless project passes cookieless', () => {
    const tags = providerTags(prompt(true))
    // The setup and the "Provider Configuration" example.
    expect(tags).toHaveLength(2)
    for (const tag of tags) expect(hasCookielessProp(tag)).toBe(true)
  })

  test('the provider configuration of a cookieless project lists the prop', () => {
    const text = prompt(true)
    const config = text.slice(text.indexOf('## Provider Configuration'))
    expect(config).toContain('  debug={process.env.NODE_ENV === ')
    expect(config).toContain('\n  cookieless\n>')
  })

  test('a persistent project’s examples leave the prop out', () => {
    const tags = providerTags(prompt(false))
    expect(tags).toHaveLength(2)
    for (const tag of tags) expect(hasCookielessProp(tag)).toBe(false)
  })
})
