// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  filterParams,
  parseFilters,
  toQuery,
  type FilterField,
} from '@temps-sdk/ds'
import type { GetProxyLogsData } from '@/api/client/types.gen'
import {
  DEFAULT_PROXY_LOG_RANGE,
  proxyLogFilters,
  proxyLogWindow,
} from './proxy-log-filters'

type ApiFilterKey = Exclude<
  keyof NonNullable<GetProxyLogsData['query']>,
  'page' | 'page_size' | 'sort_by' | 'sort_order' | 'start_date' | 'end_date'
>

// `satisfies` fails to compile when the API gains (or loses) a filter
// parameter this list does not name; the test below then holds the schema to
// the same list, so a new parameter cannot be forgotten.
const API_FILTER_KEYS = {
  project_id: true,
  environment_id: true,
  deployment_id: true,
  session_id: true,
  visitor_id: true,
  method: true,
  host: true,
  path: true,
  path_exact: true,
  client_ip: true,
  exclude_synthetic: true,
  status_code: true,
  response_time_min: true,
  response_time_max: true,
  routing_status: true,
  request_source: true,
  is_system_request: true,
  user_agent: true,
  browser: true,
  operating_system: true,
  device_type: true,
  is_bot: true,
  exclude_bots: true,
  bot_name: true,
  ai_provider: true,
  ai_agent: true,
  is_ai_agent: true,
  request_size_min: true,
  request_size_max: true,
  response_size_min: true,
  response_size_max: true,
  cache_status: true,
  container_id: true,
  upstream_host: true,
  has_error: true,
} satisfies Record<ApiFilterKey, true>

test('every filter parameter of GET /proxy-logs is owned by exactly one field', () => {
  const owned = filterParams(proxyLogFilters)
  expect(new Set(owned).size).toBe(owned.length)
  expect([...owned].sort()).toEqual(Object.keys(API_FILTER_KEYS).sort())
})

// The 32 parameters the old panel wrote, with the values it allowed.
const LEGACY_URL = [
  'deployment_id=7',
  'method=POST',
  'host=example',
  'path=%2Fapi',
  'path_exact=%2Fapi%2Forders',
  'client_ip=203.0.113.7',
  'exclude_synthetic=true',
  'status_code=500',
  'response_time_min=100',
  'response_time_max=2000',
  'routing_status=routed',
  'request_source=proxy',
  'is_system_request=true',
  'user_agent=Mozilla',
  'browser=Chrome',
  'operating_system=Windows',
  'device_type=mobile',
  'is_bot=true',
  'bot_name=GPTBot',
  'ai_provider=OpenAI',
  'ai_agent=GPTBot',
  'is_ai_agent=true',
  'request_size_min=10',
  'request_size_max=2048',
  'response_size_min=20',
  'response_size_max=4096',
  'cache_status=HIT',
  'container_id=abc123',
  'upstream_host=backend%3A8080',
  'has_error=true',
  'project_id=12',
  'environment_id=3',
].join('&')

test('a legacy URL with every old parameter parses into the request the old table sent', () => {
  const values = parseFilters(proxyLogFilters, new URLSearchParams(LEGACY_URL))
  expect(toQuery(proxyLogFilters, values)).toEqual({
    deployment_id: 7,
    method: 'POST',
    host: 'example',
    // Two boxes then, two fields now: a link carrying both keeps both.
    path: '/api',
    path_exact: '/api/orders',
    client_ip: '203.0.113.7',
    exclude_synthetic: true,
    status_code: 500,
    response_time_min: 100,
    response_time_max: 2000,
    routing_status: 'routed',
    request_source: 'proxy',
    is_system_request: true,
    user_agent: 'Mozilla',
    browser: 'Chrome',
    operating_system: 'Windows',
    device_type: 'mobile',
    is_bot: true,
    bot_name: 'GPTBot',
    ai_provider: 'OpenAI',
    ai_agent: 'GPTBot',
    is_ai_agent: true,
    request_size_min: 10,
    request_size_max: 2048,
    response_size_min: 20,
    response_size_max: 4096,
    cache_status: 'HIT',
    container_id: 'abc123',
    upstream_host: 'backend:8080',
    has_error: true,
    project_id: 12,
    environment_id: 3,
  })
})

test('an exact path on its own is sent as path_exact', () => {
  const values = parseFilters(
    proxyLogFilters,
    new URLSearchParams('path_exact=%2Fapi%2Forders')
  )
  expect(toQuery(proxyLogFilters, values)).toEqual({
    path_exact: '/api/orders',
  })
})

test('routing status offers what the proxy writes, and still takes any other value', () => {
  const field: FilterField | undefined =
    proxyLogFilters.byId.get('routing_status')
  expect(field?.kind).toBe('enum')
  const values =
    field?.kind === 'enum' ? field.options?.map((o) => o.value) : []
  expect(values).toContain('routed')
  expect(values).toContain('static_file')
  // The old list offered values the proxy never writes.
  expect(values).not.toContain('failed')
  expect(values).not.toContain('not_found')
  // A value the list does not offer still reaches the request.
  expect(values).not.toContain('future_status')
  const parsed = parseFilters(
    proxyLogFilters,
    new URLSearchParams('routing_status=future_status')
  )
  expect(toQuery(proxyLogFilters, parsed)).toEqual({
    routing_status: 'future_status',
  })
})

test('a method outside the offered list keeps its scope', () => {
  const parsed = parseFilters(
    proxyLogFilters,
    new URLSearchParams('method=TRACE')
  )
  expect(toQuery(proxyLogFilters, parsed)).toEqual({ method: 'TRACE' })
})

describe('proxyLogWindow', () => {
  const now = Date.parse('2026-08-15T12:00:00.000Z')
  const from = '2026-08-14T10:15:00.000Z'
  const to = '2026-08-15T10:15:00.000Z'
  const read = (query: Record<string, string>, scoped = false) =>
    proxyLogWindow(new URLSearchParams(query), now, scoped)

  test('the old custom encodings send both bounds unchanged', () => {
    for (const query of <Record<string, string>[]>[
      { time_range: 'custom', start_date: from, end_date: to },
      { start_date: from, end_date: to },
      { time_range: `custom:${from}/${to}` },
    ]) {
      expect(read(query)).toEqual({
        range: `custom:${from}/${to}`,
        start: from,
        end: to,
      })
    }
  })

  test('a start alone leaves the end open, so a refresh reads new requests', () => {
    expect(read({ start_date: from })).toEqual({
      range: `custom:${from}/2026-08-15T12:00:00.000Z`,
      start: from,
      end: null,
    })
  })

  test('an end alone looks back one hour from it, as the server did', () => {
    expect(read({ time_range: 'custom', end_date: to })).toEqual({
      range: `custom:2026-08-15T09:15:00.000Z/${to}`,
      start: '2026-08-15T09:15:00.000Z',
      end: to,
    })
  })

  test('a preset reads back from now with an open end', () => {
    expect(read({ time_range: '6h' })).toEqual({
      range: '6h',
      start: '2026-08-15T06:00:00.000Z',
      end: null,
    })
    expect(read({}).range).toBe(DEFAULT_PROXY_LOG_RANGE)
  })

  test('a window that ends before it starts is reported, not replaced', () => {
    expect(read({ time_range: `custom:${to}/${from}` }).problem).toBe('invalid')
    expect(read({ time_range: 'custom:soon/later' }).problem).toBe('invalid')
  })

  test('a window with no width is reported, as the time picker refuses it', () => {
    expect(read({ time_range: `custom:${to}/${to}` }).problem).toBe('invalid')
    expect(
      read({ time_range: 'custom', start_date: to, end_date: to }).problem
    ).toBe('invalid')
  })

  test('an unreadable old-style bound is reported, not treated as missing', () => {
    expect(
      read({ time_range: 'custom', start_date: 'soon', end_date: to }).problem
    ).toBe('invalid')
    expect(read({ start_date: from, end_date: 'later' }).problem).toBe(
      'invalid'
    )
    expect(
      read({ time_range: 'custom', start_date: 'soon', end_date: 'later' })
        .problem
    ).toBe('invalid')
  })

  test("an open end gets slack just under the server's five minutes, a fixed end none", () => {
    const minutesPastSevenDays = (minutes: number) =>
      new Date(now - 7 * 86_400_000 - minutes * 60_000).toISOString()
    // A start-only bookmark read two minutes late still loads.
    expect(
      read({ start_date: minutesPastSevenDays(2) }).problem
    ).toBeUndefined()
    expect(read({ start_date: minutesPastSevenDays(6) }).problem).toBe(
      'too-long'
    )
    // Headroom under the server's five minutes: it measures later, from its
    // own clock, so a window at its exact edge would be refused there.
    expect(
      read({ start_date: minutesPastSevenDays(4) }).problem
    ).toBeUndefined()
    expect(read({ start_date: minutesPastSevenDays(4.5) }).problem).toBe(
      'too-long'
    )
    expect(read({ start_date: minutesPastSevenDays(5) }).problem).toBe(
      'too-long'
    )
    const end = new Date(now).toISOString()
    expect(
      read({ time_range: `custom:${minutesPastSevenDays(0)}/${end}` }).problem
    ).toBeUndefined()
    expect(
      read({ time_range: `custom:${minutesPastSevenDays(1)}/${end}` }).problem
    ).toBe('too-long')
  })

  test('over seven days needs a service; with one, up to thirty', () => {
    expect(read({ time_range: '7d' }).problem).toBeUndefined()
    expect(read({ time_range: '30d' }).problem).toBe('too-long')
    expect(read({ time_range: '30d' }, true).problem).toBeUndefined()
    const fourteen = '2026-08-01T12:00:00.000Z'
    expect(
      read({ time_range: `custom:${fourteen}/2026-08-15T12:00:00.000Z` })
        .problem
    ).toBe('too-long')
  })
})
