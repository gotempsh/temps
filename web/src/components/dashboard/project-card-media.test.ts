// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  DEPLOYMENT_ICON_PATHS,
  projectCardMediaSources,
} from './project-card-media'

const SITE_ICONS = DEPLOYMENT_ICON_PATHS.map((path) => ({
  kind: 'favicon' as const,
  src: `https://example.temps.sh${path}`,
}))

describe('project card media fallbacks', () => {
  test('prefers the persisted service-template logo over deployment media', () => {
    expect(
      projectCardMediaSources(
        'https://example.temps.sh/dashboard',
        'screenshots/project.webp',
        '/templates/keycloak.svg'
      )
    ).toEqual([
      { kind: 'template', src: '/templates/keycloak.svg' },
      ...SITE_ICONS,
      {
        kind: 'screenshot',
        src: '/api/files/screenshots/project.webp',
      },
    ])
  })

  test('tries the deployed page favicon before its screenshot', () => {
    expect(
      projectCardMediaSources(
        'https://example.temps.sh/dashboard',
        'screenshots/project.webp'
      )
    ).toEqual([
      ...SITE_ICONS,
      {
        kind: 'screenshot',
        src: '/api/files/screenshots/project.webp',
      },
    ])
  })

  test('after /favicon.ico, tries the paths a site declares its icon at', () => {
    // A site can declare its icon only in <link rel="icon"> and answer
    // /favicon.ico with a 404 (Next.js app/icon.png is served at /icon.png).
    const favicons = projectCardMediaSources('https://example.temps.sh/a/b')
      .filter((source) => source.kind === 'favicon')
      .map((source) => source.src)
    expect(favicons[0]).toBe('https://example.temps.sh/favicon.ico')
    expect(favicons).toContain('https://example.temps.sh/icon.png')
    expect(favicons).toContain('https://example.temps.sh/icon.svg')
    expect(new Set(favicons).size).toBe(favicons.length)
  })

  test('a site that serves only /favicon.svg reaches it, with /favicon.ico first and the touch icon after', () => {
    const favicons = projectCardMediaSources(
      'https://app.example.com/some/page?q=1',
      'screenshots/project.webp'
    )
      .filter((source) => source.kind === 'favicon')
      .map((source) => source.src)
    const ico = favicons.indexOf('https://app.example.com/favicon.ico')
    const svg = favicons.indexOf('https://app.example.com/favicon.svg')
    const touch = favicons.indexOf(
      'https://app.example.com/apple-touch-icon.png'
    )
    expect(ico).toBe(0)
    expect(svg).toBeGreaterThan(ico)
    expect(touch).toBeGreaterThan(svg)
    // Every candidate sits on the deployment's origin, never under its path.
    for (const src of favicons)
      expect(new URL(src).origin).toBe('https://app.example.com')
  })

  test('keeps an absolute screenshot storage path valid', () => {
    expect(projectCardMediaSources(null, '/screenshots/project.webp')).toEqual([
      {
        kind: 'screenshot',
        src: '/api/files/screenshots/project.webp',
      },
    ])
  })

  test('returns no image candidates when the project has no deployment media', () => {
    expect(projectCardMediaSources()).toEqual([])
  })

  test('ignores malformed deployment URLs but preserves the screenshot fallback', () => {
    expect(
      projectCardMediaSources('not a URL', 'screenshots/project.webp')
    ).toEqual([
      {
        kind: 'screenshot',
        src: '/api/files/screenshots/project.webp',
      },
    ])
  })
})
