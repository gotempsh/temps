// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  trackerIsCookieless,
  withCookielessTracker,
} from './analytics-tracker-snippets'

const PROVIDER_MULTI_LINE = `<TempsAnalyticsProvider
  basePath="https://analytics.example.test"
  ingestKey="pa_example"
>
  {children}
</TempsAnalyticsProvider>`

const SCRIPT_TAG = `<script
  defer
  data-base-path="https://analytics.example.test"
  data-ingest-key="pa_example"
  src="https://cdn.example.test/temps.min.js">
</script>`

describe('withCookielessTracker', () => {
  test('leaves a persistent project’s snippets as they are', () => {
    expect(withCookielessTracker(PROVIDER_MULTI_LINE, false)).toBe(
      PROVIDER_MULTI_LINE
    )
    expect(withCookielessTracker(SCRIPT_TAG, false)).toBe(SCRIPT_TAG)
  })

  test('adds cookieless to a multi-line provider tag, one prop per line', () => {
    expect(withCookielessTracker(PROVIDER_MULTI_LINE, true))
      .toBe(`<TempsAnalyticsProvider
  basePath="https://analytics.example.test"
  ingestKey="pa_example"
  cookieless
>
  {children}
</TempsAnalyticsProvider>`)
  })

  test('adds cookieless to inline and bare provider tags', () => {
    expect(
      withCookielessTracker(
        '<TempsAnalyticsProvider basePath="/api/_temps">{children}</TempsAnalyticsProvider>',
        true
      )
    ).toBe(
      '<TempsAnalyticsProvider basePath="/api/_temps" cookieless>{children}</TempsAnalyticsProvider>'
    )
    expect(
      withCookielessTracker(
        '<TempsAnalyticsProvider>\n  <App />\n</TempsAnalyticsProvider>',
        true
      )
    ).toBe(
      '<TempsAnalyticsProvider cookieless>\n  <App />\n</TempsAnalyticsProvider>'
    )
  })

  test('adds data-cookieless to the tracker script tag before src', () => {
    expect(withCookielessTracker(SCRIPT_TAG, true)).toBe(`<script
  defer
  data-base-path="https://analytics.example.test"
  data-ingest-key="pa_example"
  data-cookieless="true"
  src="https://cdn.example.test/temps.min.js">
</script>`)
  })

  test('touches neither other scripts nor a tag already cookieless', () => {
    const other = '<script src="/app.js"></script>'
    expect(withCookielessTracker(other, true)).toBe(other)
    const already =
      '<TempsAnalyticsProvider cookieless>{children}</TempsAnalyticsProvider>'
    expect(withCookielessTracker(already, true)).toBe(already)
    const twice = withCookielessTracker(
      withCookielessTracker(SCRIPT_TAG, true),
      true
    )
    expect(twice.match(/data-cookieless/g)?.length).toBe(1)
  })
})

describe('cookieless in a prop value', () => {
  test('a host name containing the word still gets the prop and attribute', () => {
    const react = `<TempsAnalyticsProvider
  basePath="https://cookieless.example.test/api/_temps"
  ingestKey="pa_example"
>
  {children}
</TempsAnalyticsProvider>`
    expect(withCookielessTracker(react, true)).toContain(
      '  ingestKey="pa_example"\n  cookieless\n>'
    )
    const script = `<script
  defer
  data-base-path="https://data-cookieless=.example.test"
  src="https://cdn.example.test/temps.min.js">
</script>`
    expect(withCookielessTracker(script, true)).toContain(
      '\n  data-cookieless="true"\n  src='
    )
  })
})

describe('trackerIsCookieless', () => {
  test('only a project known to be persistent gets the persistent snippet', () => {
    expect(trackerIsCookieless('persistent')).toBe(false)
    expect(trackerIsCookieless('cookieless')).toBe(true)
    // Still loading, or the settings could not be read.
    expect(trackerIsCookieless(undefined)).toBe(true)
  })
})
