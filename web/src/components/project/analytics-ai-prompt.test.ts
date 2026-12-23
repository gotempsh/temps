// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { describe, expect, test } from 'bun:test'
import { readdirSync, readFileSync } from 'node:fs'
import path from 'node:path'
import { COOKIELESS_SDK_VERSION } from '@/lib/cookieless-sdk'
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
    expect(config).toContain('  ignoreLocalhost={true}\n')
    expect(config).toContain('\n  cookieless\n>')
  })

  test('a persistent project’s examples leave the prop out', () => {
    const tags = providerTags(prompt(false))
    expect(tags).toHaveLength(2)
    for (const tag of tags) expect(hasCookielessProp(tag)).toBe(false)
  })
})

/** The React SDK's source, in this repository. */
const SDK_SRC = path.resolve(
  import.meta.dir,
  '../../../../sdks/node/packages/react-analytics/src'
)
const sdkSource = readdirSync(SDK_SRC)
  .filter((file) => /\.tsx?$/.test(file))
  .map((file) => readFileSync(path.join(SDK_SRC, file), 'utf8'))
  .join('\n')

/** The props `TempsAnalyticsProvider` destructures, i.e. the ones it reads. */
function providerProps(): Set<string> {
  const start = sdkSource.indexOf('export function TempsAnalyticsProvider({')
  const end = sdkSource.indexOf('}: TempsAnalyticsProviderProps', start)
  expect(start).toBeGreaterThan(-1)
  const names = sdkSource
    .slice(start, end)
    .split('\n')
    .slice(1)
    .map((line) => line.trim().match(/^([A-Za-z]+)/)?.[1])
  return new Set(names.filter((name): name is string => Boolean(name)))
}

/** The prop names of a `<TempsAnalyticsProvider …>` opening tag. */
function tagProps(tag: string): string[] {
  const body = tag.replace(/^<TempsAnalyticsProvider/, '').replace(/>$/, '')
  // Drop values (strings and `{…}` expressions) and keep the names.
  const names = body
    .replace(/"[^"]*"/g, '')
    .replace(/\{[^{}]*(\{[^{}]*\}[^{}]*)*\}/g, '')
    .match(/[A-Za-z]+/g)
  return names ?? []
}

describe('the analytics hand-off prompt matches the React SDK', () => {
  test('every provider prop it shows is one the provider takes', () => {
    const known = providerProps()
    for (const cookieless of [true, false]) {
      for (const tag of providerTags(prompt(cookieless))) {
        for (const prop of tagProps(tag)) {
          expect({ prop, known: known.has(prop) }).toEqual({
            prop,
            known: true,
          })
        }
      }
    }
  })

  test('every hook it calls without arguments takes none', () => {
    const text = prompt(false)
    const called = [...text.matchAll(/= (use[A-Za-z]+)\(\)/g)].map((m) => m[1])
    expect(called).toContain('useTempsAnalytics')
    for (const hook of called) {
      const signature = sdkSource.match(
        new RegExp(`export function ${hook}\\(([^)]*)\\)`)
      )
      expect({ hook, exported: Boolean(signature) }).toEqual({
        hook,
        exported: true,
      })
      // A parameter without a default is required: calling the hook bare
      // passes undefined and it throws.
      const params = (signature?.[1] ?? '').trim()
      expect({ hook, params: params === '' || params.includes('=') }).toEqual({
        hook,
        params: true,
      })
    }
  })

  test('everything it takes from useTempsAnalytics is in the SDK context', () => {
    const start = sdkSource.indexOf('export interface AnalyticsContextValue')
    expect(start).toBeGreaterThan(-1)
    const context = sdkSource.slice(start, sdkSource.indexOf('\n}', start))
    const taken = [
      ...prompt(false).matchAll(/const \{([^}]*)\} = useTempsAnalytics\(\)/g),
    ].flatMap((m) => m[1].split(',').map((name) => name.trim()))
    expect(taken).toContain('identify')
    expect(taken).toContain('reset')
    for (const name of taken) {
      expect({
        name,
        known: new RegExp(`^\\s*${name}\\??:`, 'm').test(context),
      }).toEqual({ name, known: true })
    }
  })

  test('every hook in the table is exported by the SDK', () => {
    const table = prompt(false).match(/\| `(use[A-Za-z]+)` \|/g) ?? []
    expect(table.length).toBeGreaterThan(0)
    for (const row of table) {
      const hook = row.slice(3, -3)
      expect({
        hook,
        exported: sdkSource.includes(`export function ${hook}(`),
      }).toEqual({ hook, exported: true })
    }
  })
})

describe('the Temps skill shortcut and identity mode', () => {
  // The skill installs the default, persistent tracker: a cookieless
  // project's prompt must not let the agent stop there.
  test('a cookieless project is told to pass cookieless and keep the setup', () => {
    const text = prompt(true)
    expect(text).toContain(
      '/temps add analytics with the cookieless prop on TempsAnalyticsProvider'
    )
    expect(text).not.toContain('skip the manual steps')
    expect(text).toContain('every `TempsAnalyticsProvider` passes `cookieless`')
  })

  test('a persistent project keeps the one-command shortcut', () => {
    const text = prompt(false)
    expect(text).toContain('\n/temps add analytics\n')
    expect(text).toContain('skip the manual steps below')
  })
})

describe('identifying users and identity mode', () => {
  const identifySection = (text: string) =>
    text.slice(
      text.indexOf('## Identify Users'),
      text.indexOf('## Verification')
    )

  // `identify` stores nothing for a cookieless project: an agent handed the
  // example would add code that silently records no user.
  test('a cookieless project is told identify records nothing, not given code', () => {
    const section = identifySection(prompt(true))
    expect(section).not.toContain('identify(')
    expect(section).toContain('do not call `identify`')
    expect(section).toContain('switches visitor identity to persistent')
  })

  test('a persistent project keeps the identify example', () => {
    const section = identifySection(prompt(false))
    expect(section).toContain('identify(user.id, {')
    expect(section).not.toContain('cookieless')
  })

  // The pinned release's `identify` is real. On a shared browser the
  // signed-out user stays the visitor until `reset()`, and the next person's
  // `identify` relabels that visitor.
  test('a persistent project resets the visitor at sign-out, before the app signs out', () => {
    const section = identifySection(prompt(false))
    expect(section).toContain('const { reset } = useTempsAnalytics();')
    const reset = section.indexOf('await resetAnalytics();')
    const signOut = section.indexOf('await signOut();')
    expect(reset).toBeGreaterThan(-1)
    expect(signOut).toBeGreaterThan(reset)
  })

  // `reset()` rejects when the server did not confirm it; its cookie still
  // names the signed-out visitor, so one silent attempt is not enough.
  test('a persistent project is told to retry a reset Temps did not confirm', () => {
    const section = identifySection(prompt(false))
    expect(section).toContain('`reset()` rejects when Temps did not confirm it')
    expect(section).toMatch(/catch \(error\) \{[\s\S]*throw error;/)
    expect(section).toContain(
      'never call `identify` for anyone else before a reset has succeeded'
    )
    expect(section).toContain('If every attempt fails')
  })

  test('a cookieless project gets no sign-out code: it has no visitor to forget', () => {
    const section = identifySection(prompt(true))
    expect(section).not.toContain('reset()')
  })

  // The release npm tags `latest` accepts `identify` and sends nothing, so
  // a prompt that shows the call installs one that implements it.
  test('a persistent project installs the release whose identify works', () => {
    const text = prompt(false)
    expect(text).toContain(
      `npm install @temps-sdk/react-analytics@${COOKIELESS_SDK_VERSION}\n`
    )
    expect(text).not.toMatch(/install @temps-sdk\/react-analytics(?!@)/)
    expect(identifySection(text)).toContain(
      `needs \`@temps-sdk/react-analytics@${COOKIELESS_SDK_VERSION}\``
    )
  })
})
