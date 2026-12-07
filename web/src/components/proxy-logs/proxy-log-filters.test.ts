// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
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
  proxyLogTimeRange,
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
    // `path` and `path_exact` were two boxes; they are one field now, and
    // "contains" (the search box) is declared first.
    path: '/api',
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
  expect(
    parseFilters(
      proxyLogFilters,
      new URLSearchParams('routing_status=password_wall')
    )
  ).toEqual({ routing_status: 'password_wall' })
})

test('the old custom-window encodings read as a custom window', () => {
  const now = Date.parse('2026-08-15T12:00:00.000Z')
  const from = '2026-08-14T10:15:00.000Z'
  const to = '2026-08-15T10:15:00.000Z'
  expect(
    proxyLogTimeRange(
      new URLSearchParams({
        time_range: 'custom',
        start_date: from,
        end_date: to,
      }),
      now
    )
  ).toBe(`custom:${from}/${to}`)
  expect(
    proxyLogTimeRange(
      new URLSearchParams({ start_date: from, end_date: to }),
      now
    )
  ).toBe(`custom:${from}/${to}`)
  // A start with no end runs to now.
  expect(
    proxyLogTimeRange(new URLSearchParams({ start_date: from }), now)
  ).toBe(`custom:${from}/2026-08-15T12:00:00.000Z`)
  expect(
    proxyLogTimeRange(
      new URLSearchParams({ time_range: `custom:${from}/${to}` }),
      now
    )
  ).toBe(`custom:${from}/${to}`)
  expect(
    proxyLogTimeRange(new URLSearchParams({ time_range: '7d' }), now)
  ).toBe('7d')
  expect(proxyLogTimeRange(new URLSearchParams(), now)).toBe(
    DEFAULT_PROXY_LOG_RANGE
  )
  expect(
    proxyLogTimeRange(new URLSearchParams({ time_range: 'custom' }), now)
  ).toBe(DEFAULT_PROXY_LOG_RANGE)
})
