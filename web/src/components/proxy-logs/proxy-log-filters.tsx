// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { defineFilters, type FilterOption } from '@temps-sdk/ds'
import { AlertTriangle, Bot, EyeOff } from 'lucide-react'
import { AiAgentLogo } from '@/components/ui/ai-agent-logo'
import { AI_PROVIDERS } from '@/lib/ai-agents'

/** Common status codes, grouped by class, offered under the status code box. */
export const STATUS_CODE_OPTIONS: readonly FilterOption[] = [
  ['200', 'OK', 'Success (2xx)'],
  ['201', 'Created', 'Success (2xx)'],
  ['202', 'Accepted', 'Success (2xx)'],
  ['204', 'No content', 'Success (2xx)'],
  ['301', 'Moved permanently', 'Redirection (3xx)'],
  ['302', 'Found', 'Redirection (3xx)'],
  ['304', 'Not modified', 'Redirection (3xx)'],
  ['307', 'Temporary redirect', 'Redirection (3xx)'],
  ['308', 'Permanent redirect', 'Redirection (3xx)'],
  ['400', 'Bad request', 'Client error (4xx)'],
  ['401', 'Unauthorized', 'Client error (4xx)'],
  ['403', 'Forbidden', 'Client error (4xx)'],
  ['404', 'Not found', 'Client error (4xx)'],
  ['405', 'Method not allowed', 'Client error (4xx)'],
  ['409', 'Conflict', 'Client error (4xx)'],
  ['422', 'Unprocessable entity', 'Client error (4xx)'],
  ['429', 'Too many requests', 'Client error (4xx)'],
  ['500', 'Internal server error', 'Server error (5xx)'],
  ['502', 'Bad gateway', 'Server error (5xx)'],
  ['503', 'Service unavailable', 'Server error (5xx)'],
  ['504', 'Gateway timeout', 'Server error (5xx)'],
].map(([value, label, group]) => ({ value, label, group }))

/**
 * The commonest values the proxy writes to `routing_status` (see
 * `crates/temps-proxy/src`), in rough order of how often they appear. The
 * proxy writes several dozen more for its gates (password walls, previews,
 * edge rules), so any other value can be typed (`allowCustom`).
 */
export const ROUTING_STATUS_OPTIONS: readonly FilterOption[] = [
  ['routed', 'Routed'],
  ['redirected', 'Redirected'],
  ['http_to_https_redirect', 'HTTPS redirect'],
  ['static_file', 'Static file'],
  ['static_file_not_found_page', 'Static not-found page'],
  ['no_project', 'No service'],
  ['invalid_host', 'Invalid host'],
  ['error', 'Error'],
  ['pending', 'Pending'],
  ['acme_challenge', 'ACME challenge'],
  ['rate_limited', 'Rate limited'],
  ['connection_limit_exceeded', 'Connection limit exceeded'],
  ['request_policy_denied', 'Request policy denied'],
  ['edge_rule_blocked', 'Edge rule blocked'],
  ['password_wall', 'Password wall'],
  ['preview', 'Preview'],
  ['preview_rate_limited', 'Preview rate limited'],
  ['ingress_endpoint_unavailable', 'Ingress endpoint unavailable'],
  ['path_route_unavailable', 'Path route unavailable'],
].map(([value, label]) => ({ value, label, keywords: [value] }))

const AI_PROVIDER_OPTIONS: readonly FilterOption[] = AI_PROVIDERS.map(
  ({ provider, agents }) => ({
    value: provider,
    icon: <AiAgentLogo provider={provider} size={14} />,
    keywords: agents,
  })
)

/** Every agent, each with its provider's logo; the page narrows it to one provider. */
export const AI_AGENT_OPTIONS: readonly FilterOption[] = AI_PROVIDERS.flatMap(
  ({ provider, agents }) =>
    agents.map((agent) => ({
      value: agent,
      icon: <AiAgentLogo provider={provider} agent={agent} size={14} />,
      keywords: [provider],
    }))
)

const MS = [
  { label: 'ms', factor: 1 },
  { label: 's', factor: 1000 },
] as const
const BYTES = [
  { label: 'B', factor: 1 },
  { label: 'KB', factor: 1024 },
  { label: 'MB', factor: 1024 * 1024 },
] as const

/**
 * Every filter `GET /proxy-logs` takes. Field ids and URL parameters are the
 * API's own names, unchanged from the old panel, so every bookmark and
 * `apiTrafficProxyLogsUrl` link keeps working. `host`, `path`, `user_agent`,
 * `bot_name` and `upstream_host` match by substring on the server; everything
 * else is equality on one value (`proxy_log_service.rs`).
 */
export const proxyLogFilters = defineFilters({
  groups: [
    'Request',
    'Performance',
    'Client',
    'Routing',
    'AI',
    'Infrastructure',
  ],
  fields: [
    {
      id: 'method',
      label: 'Method',
      group: 'Request',
      kind: 'enum',
      options: ['GET', 'POST', 'PUT', 'DELETE', 'PATCH', 'HEAD', 'OPTIONS'].map(
        (value) => ({ value })
      ),
    },
    {
      id: 'host',
      label: 'Host',
      group: 'Request',
      kind: 'text',
      mono: true,
      operators: { contains: 'host' },
      placeholder: 'example.com',
    },
    {
      id: 'path',
      label: 'Path',
      group: 'Request',
      kind: 'text',
      mono: true,
      operators: { contains: 'path', is: 'path_exact' },
      placeholder: '/api/orders',
    },
    {
      id: 'status_code',
      label: 'Status code',
      group: 'Request',
      kind: 'number',
      min: 100,
      max: 599,
      options: STATUS_CODE_OPTIONS,
      placeholder: '500',
      keywords: ['http'],
    },
    {
      id: 'response_time',
      label: 'Response time',
      group: 'Performance',
      kind: 'number-range',
      minParam: 'response_time_min',
      maxParam: 'response_time_max',
      units: MS,
      keywords: ['latency', 'duration'],
    },
    {
      id: 'request_size',
      label: 'Request size',
      group: 'Performance',
      kind: 'number-range',
      minParam: 'request_size_min',
      maxParam: 'request_size_max',
      units: BYTES,
    },
    {
      id: 'response_size',
      label: 'Response size',
      group: 'Performance',
      kind: 'number-range',
      minParam: 'response_size_min',
      maxParam: 'response_size_max',
      units: BYTES,
    },
    {
      id: 'client_ip',
      label: 'Client IP',
      group: 'Client',
      kind: 'text',
      mono: true,
      operators: { is: 'client_ip' },
      placeholder: '203.0.113.7',
      keywords: ['address'],
    },
    {
      id: 'device_type',
      label: 'Device',
      group: 'Client',
      kind: 'enum',
      options: [
        { value: 'desktop', label: 'Desktop' },
        { value: 'mobile', label: 'Mobile' },
        { value: 'tablet', label: 'Tablet' },
      ],
    },
    {
      id: 'browser',
      label: 'Browser',
      group: 'Client',
      kind: 'text',
      operators: { is: 'browser' },
      placeholder: 'Chrome',
    },
    {
      id: 'operating_system',
      label: 'Operating system',
      group: 'Client',
      kind: 'text',
      operators: { is: 'operating_system' },
      placeholder: 'Windows',
      keywords: ['os'],
    },
    {
      id: 'user_agent',
      label: 'User agent',
      group: 'Client',
      kind: 'text',
      mono: true,
      operators: { contains: 'user_agent' },
      placeholder: 'Mozilla/5.0',
      keywords: ['ua'],
    },
    {
      id: 'is_bot',
      label: 'Bots',
      group: 'Client',
      kind: 'boolean',
      trueLabel: 'Bots only',
      falseLabel: 'No bots',
      keywords: ['crawler'],
    },
    {
      id: 'exclude_bots',
      label: 'Hide bots',
      group: 'Client',
      kind: 'flag',
      activeLabel: 'Bots hidden',
      keywords: ['crawler'],
    },
    {
      id: 'bot_name',
      label: 'Bot name',
      group: 'Client',
      kind: 'text',
      operators: { contains: 'bot_name' },
      placeholder: 'Googlebot',
      keywords: ['crawler'],
    },
    {
      id: 'session_id',
      label: 'Session ID',
      group: 'Client',
      kind: 'number',
      min: 1,
    },
    {
      id: 'visitor_id',
      label: 'Visitor ID',
      group: 'Client',
      kind: 'number',
      min: 1,
    },
    {
      id: 'routing_status',
      label: 'Routing status',
      group: 'Routing',
      kind: 'enum',
      allowCustom: true,
      options: ROUTING_STATUS_OPTIONS,
    },
    {
      id: 'request_source',
      label: 'Request source',
      group: 'Routing',
      kind: 'enum',
      allowCustom: true,
      options: [
        { value: 'proxy', label: 'Proxy' },
        { value: 'api', label: 'API' },
        { value: 'console', label: 'Console' },
        { value: 'cli', label: 'CLI' },
        { value: 'temps_monitor', label: 'Temps monitor' },
      ],
    },
    {
      id: 'is_system_request',
      label: 'System requests',
      group: 'Routing',
      kind: 'boolean',
      trueLabel: 'System only',
      falseLabel: 'No system requests',
    },
    {
      id: 'exclude_synthetic',
      label: 'Exclude Temps monitor',
      group: 'Routing',
      kind: 'flag',
      activeLabel: 'Temps monitor excluded',
      keywords: ['synthetic', 'uptime'],
    },
    {
      id: 'has_error',
      label: 'Proxy error',
      group: 'Routing',
      kind: 'boolean',
      trueLabel: 'With an error',
      falseLabel: 'Without an error',
      keywords: ['failed'],
    },
    {
      id: 'is_ai_agent',
      label: 'AI agents',
      group: 'AI',
      kind: 'boolean',
      trueLabel: 'AI agents only',
      falseLabel: 'No AI agents',
    },
    {
      id: 'ai_provider',
      label: 'AI provider',
      group: 'AI',
      kind: 'enum',
      options: AI_PROVIDER_OPTIONS,
      resets: ['ai_agent'],
    },
    {
      id: 'ai_agent',
      label: 'AI agent',
      group: 'AI',
      kind: 'enum',
      options: AI_AGENT_OPTIONS,
    },
    {
      id: 'project_id',
      label: 'Service',
      group: 'Infrastructure',
      kind: 'enum',
      integer: true,
      resets: ['environment_id'],
      keywords: ['project'],
    },
    {
      id: 'environment_id',
      label: 'Environment',
      group: 'Infrastructure',
      kind: 'enum',
      integer: true,
    },
    {
      id: 'deployment_id',
      label: 'Deployment ID',
      group: 'Infrastructure',
      kind: 'number',
      min: 1,
    },
    {
      id: 'container_id',
      label: 'Container ID',
      group: 'Infrastructure',
      kind: 'text',
      mono: true,
      operators: { is: 'container_id' },
    },
    {
      id: 'upstream_host',
      label: 'Upstream host',
      group: 'Infrastructure',
      kind: 'text',
      mono: true,
      operators: { contains: 'upstream_host' },
      placeholder: 'backend:8080',
    },
    {
      id: 'cache_status',
      label: 'Cache status',
      group: 'Infrastructure',
      kind: 'text',
      operators: { is: 'cache_status' },
      placeholder: 'HIT',
    },
  ],
  presets: [
    {
      id: 'ai',
      label: 'AI agents',
      icon: Bot,
      title: 'Only requests from AI crawlers and assistants',
      field: 'is_ai_agent',
      value: true,
    },
    {
      id: 'hide-bots',
      label: 'Hide bots',
      icon: EyeOff,
      title:
        'Hide requests detected as bots; requests with no detection data stay',
      field: 'exclude_bots',
      value: true,
    },
    {
      id: 'errors',
      label: 'Errors',
      icon: AlertTriangle,
      title: 'Only requests the proxy recorded an error for',
      field: 'has_error',
      value: true,
    },
  ],
  search: { field: 'path', operator: 'contains', placeholder: 'Search path…' },
})

/** The service caps a window at 7 days, or 30 once it is scoped to a service. */
export function proxyLogMaxRangeDays(projectScoped: boolean): number {
  return projectScoped ? 30 : 7
}

/**
 * The time range for the proxy-log URL, in the canonical `time_range` encoding
 * (`1h`, `custom:<from>/<to>`). Older links carry `time_range=custom` with
 * `start_date`/`end_date`, or the dates alone; both read as a custom window.
 */
export function proxyLogTimeRange(
  params: URLSearchParams,
  now: number
): string {
  const range = params.get('time_range')
  const start = params.get('start_date')
  const end = params.get('end_date')
  const legacyCustom = range === 'custom' || (!range && (start || end))
  if (legacyCustom && start && Number.isFinite(Date.parse(start))) {
    const to =
      end && Number.isFinite(Date.parse(end))
        ? end
        : new Date(now).toISOString()
    return `custom:${start}/${to}`
  }
  if (!range || range === 'custom') return DEFAULT_PROXY_LOG_RANGE
  return range
}

/**
 * One hour, not a day: the listing's cost is linear in how much time the
 * window spans, because `ORDER BY timestamp DESC` cannot be answered from the
 * sort key when no service is selected. Measured on 150M rows, whole
 * endpoint: 7.7ms over 1h against 123ms over 24h and 1.3s over 7d. Kept in
 * step with `temps_core::time_window::DEFAULT_LOOKBACK_HOURS`.
 */
export const DEFAULT_PROXY_LOG_RANGE = '1h'
