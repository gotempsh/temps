// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { describe, expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import path from 'node:path'
import {
  NEXT_PAGES_PROXY_ENV,
  NEXT_PAGES_PROXY_ROUTE,
} from './analytics-proxy-route'

/** The public ingest routes the Rust handlers register, under `/api`. */
function ingestRoutes(): string[] {
  const crates = path.resolve(import.meta.dir, '../../../../crates')
  const sources = [
    'temps-analytics-events/src/handlers/events_handler.rs',
    'temps-analytics-performance/src/handlers/handler.rs',
  ].map((file) => readFileSync(path.join(crates, file), 'utf8'))
  return sources.flatMap((source) =>
    [...source.matchAll(/\.route\(\s*"(\/_temps\/[^"]+)"/g)].map(
      (m) => `/api${m[1]}`
    )
  )
}

describe('the Next.js Pages Router proxy route', () => {
  test('forwards each tracker path to the same Temps ingest route', () => {
    // The route file sits where the tracker's default basePath posts.
    expect(NEXT_PAGES_PROXY_ROUTE).toStartWith(
      '// pages/api/_temps/[...path].ts'
    )
    expect(NEXT_PAGES_PROXY_ROUTE).toContain(
      '`${process.env.TEMPS_URL}/api/_temps/${path}`'
    )
    // Temps has no such route; it was the old target.
    expect(NEXT_PAGES_PROXY_ROUTE).not.toContain('/api/analytics/')
    expect(NEXT_PAGES_PROXY_ROUTE).not.toContain('Authorization')
  })

  test('the routes it reaches exist on the server', () => {
    const routes = ingestRoutes()
    for (const route of [
      '/api/_temps/event',
      '/api/_temps/speed',
      '/api/_temps/speed/update',
    ]) {
      expect(routes).toContain(route)
    }
  })

  test('it sends the project ingest key its env example defines', () => {
    expect(NEXT_PAGES_PROXY_ROUTE).toContain(
      "headers['X-Temps-Analytics-Key'] = key"
    )
    for (const name of ['TEMPS_URL', 'TEMPS_ANALYTICS_KEY']) {
      expect(NEXT_PAGES_PROXY_ENV).toContain(`${name}=`)
      expect(NEXT_PAGES_PROXY_ROUTE).toContain(`process.env.${name}`)
    }
  })
})
