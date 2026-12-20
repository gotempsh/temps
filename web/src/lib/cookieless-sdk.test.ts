// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { analyticsSnippets } from '@/components/observability/observability-setup'
import { analyticsAiPrompt } from '@/components/project/analytics-ai-prompt'
import { sdkFrameworkSetups } from '@/components/project/analytics-framework-setups'
import { withCookielessTracker } from '@/components/project/analytics-tracker-snippets'
import {
  COOKIELESS_SDK_VERSION,
  pinCookielessSdk,
  sdkInstallCommand,
} from './cookieless-sdk'
import { signalFixture } from './ingest-setup.fixture'
import { monitoringSetupPrompt } from './monitoring-setup-prompt'
import { cookielessSnippets } from './visitor-identity'

const PACKAGES =
  /@temps-sdk\/(?:react-analytics|analytics-browser|analytics-core)/g

/**
 * Every place a text names a Temps SDK package to install or load, except
 * an import (`from '@temps-sdk/...'`), which takes no version.
 */
function sdkReferences(text: string): string[] {
  const references: string[] = []
  for (const match of text.matchAll(PACKAGES)) {
    const before = text.slice(Math.max(0, match.index - 6), match.index)
    if (/from ['"]$/.test(before)) continue
    references.push(text.slice(match.index, match.index + 60))
  }
  return references
}

function expectPinned(label: string, text: string) {
  expect(text, label).not.toContain('@latest')
  const references = sdkReferences(text)
  for (const reference of references) {
    expect(reference, `${label}: ${reference}`).toStartWith(
      `${reference.match(PACKAGES)?.[0]}@${COOKIELESS_SDK_VERSION}`
    )
  }
  return references.length
}

const PACKAGE_MANAGERS = ['npm', 'yarn', 'pnpm', 'bun']

/** Every cookieless snippet, install command and prompt the console hands out. */
function cookielessTexts(): [string, string][] {
  const texts: [string, string][] = []
  for (const snippet of analyticsSnippets(true)) {
    texts.push([`guide ${snippet.value} install`, snippet.install ?? ''])
    texts.push([`guide ${snippet.value} code`, snippet.code])
  }
  const identity = cookielessSnippets()
  texts.push(['identity card react', identity.react])
  texts.push(['identity card script', identity.script])
  for (const framework of sdkFrameworkSetups('demo')) {
    const pkg = framework.packageName ?? '@temps-sdk/react-analytics'
    for (const pm of PACKAGE_MANAGERS) {
      texts.push([
        `wizard ${framework.id} ${pm}`,
        sdkInstallCommand(pm, pkg, true),
      ])
    }
    texts.push([
      `wizard ${framework.id} setup`,
      withCookielessTracker(framework.setupCode, true),
    ])
    texts.push([
      `wizard ${framework.id} prompt`,
      analyticsAiPrompt({
        framework: {
          ...framework,
          setupCode: withCookielessTracker(framework.setupCode, true),
        },
        installCommand: sdkInstallCommand('npm', pkg, true),
        cookieless: true,
      }),
    ])
  }
  texts.push([
    'ingest key script',
    withCookielessTracker(
      `<script
  defer
  data-base-path="https://temps.example.com/api/_temps"
  data-ingest-key="pa_example"
  src="https://cdn.jsdelivr.net/npm/@temps-sdk/analytics-browser@latest/dist/temps.min.js">
</script>`,
      true
    ),
  ])
  texts.push([
    'plain HTTP analytics prompt',
    monitoringSetupPrompt(
      'analytics',
      { id: 42, name: 'My app', slug: 'my-app' },
      'https://console.example.com',
      signalFixture('analytics'),
      { cookieless: true }
    ),
  ])
  return texts
}

describe('cookieless snippets install a release that honours the option', () => {
  test('every package they install or load is pinned, never latest', () => {
    let references = 0
    for (const [label, text] of cookielessTexts()) {
      references += expectPinned(label, text)
    }
    // The sweep found the installs, script URLs and prompt mentions.
    expect(references).toBeGreaterThan(20)
  })

  test('the script tag loads the pinned build from the CDN', () => {
    const [, script] = analyticsSnippets(true)
    expect(script.code).toContain(
      `https://cdn.jsdelivr.net/npm/@temps-sdk/analytics-browser@${COOKIELESS_SDK_VERSION}/dist/temps.min.js`
    )
    expect(cookielessSnippets().script).toContain(
      `@temps-sdk/analytics-browser@${COOKIELESS_SDK_VERSION}/dist/temps.min.js`
    )
  })

  test('persistent snippets keep the unpinned package', () => {
    expect(sdkInstallCommand('pnpm', '@temps-sdk/react-analytics', false)).toBe(
      'pnpm add @temps-sdk/react-analytics'
    )
    const [react, script] = analyticsSnippets(false)
    expect(react.install).toBe('npm install @temps-sdk/react-analytics')
    expect(script.code).toContain('@temps-sdk/analytics-browser@latest/')
  })

  test('imports keep the bare package name', () => {
    const pinned = pinCookielessSdk(
      "// npm install @temps-sdk/react-analytics\nimport { TempsAnalyticsProvider } from '@temps-sdk/react-analytics'"
    )
    expect(pinned).toBe(
      `// npm install @temps-sdk/react-analytics@${COOKIELESS_SDK_VERSION}\nimport { TempsAnalyticsProvider } from '@temps-sdk/react-analytics'`
    )
  })
})
