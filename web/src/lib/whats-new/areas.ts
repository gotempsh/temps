// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ChangeEntry } from './changelog'

/**
 * Where in the console a change is found.
 *
 * A release lists dozens of changes, and a list that long is not read. They
 * are grouped by the part of the product they belong to, and each group
 * links to the page where that part is used, so "what is new" also says
 * "and here it is".
 */
export interface WhatsNewArea {
  id: string
  label: string
  /** The console page the area's changes are used from. */
  href?: string
  /** What the link to `href` is called: the page's own name. */
  linkLabel?: string
  /** The commit scopes filed under the area. */
  scopes: readonly string[]
}

/** In the order a release shows them. */
export const WHATS_NEW_AREAS: readonly WhatsNewArea[] = [
  {
    id: 'deployments',
    label: 'Deployments',
    href: '/projects',
    linkLabel: 'Projects',
    scopes: [
      'builds',
      'ci-tokens',
      'compose',
      'deployer',
      'deployments',
      'environments',
      'import',
      'presets',
      'preview',
      'preview-gateway',
      'project-groups',
      'projects',
      'runtime-health',
      'screenshots',
      'workload',
    ],
  },
  {
    id: 'databases',
    label: 'Databases and backups',
    href: '/storage',
    linkLabel: 'Databases',
    scopes: [
      'backup',
      'blob',
      'database',
      'kv',
      'managed-services',
      'mariadb',
      'postgres',
      'postgres-cluster',
      'postgres-ha',
      'providers',
      'restore',
      'services',
      'storage',
    ],
  },
  {
    id: 'domains',
    label: 'Domains and networking',
    href: '/domains',
    linkLabel: 'Domains',
    scopes: [
      'dns',
      'domains',
      'edge-rules',
      'egress',
      'ingress',
      'network',
      'proxy',
      'reachability',
      'routes',
      'tls',
    ],
  },
  {
    id: 'observability',
    label: 'Logs, traces and analytics',
    href: '/logs',
    linkLabel: 'Logs',
    scopes: [
      'analytics',
      'error-tracking',
      'funnels',
      'logs',
      'metrics',
      'otel',
      'revenue',
      'session-replay',
      'traces',
    ],
  },
  {
    id: 'alerts',
    label: 'Monitoring and alerts',
    href: '/monitoring/alarms',
    linkLabel: 'Alerts',
    scopes: [
      'alarms',
      'cron',
      'crons',
      'monitoring',
      'notifications',
      'status-page',
      'status-pages',
    ],
  },
  {
    id: 'security',
    label: 'Security and access',
    href: '/settings/security',
    linkLabel: 'Security',
    scopes: [
      'access',
      'admin-gate',
      'api-keys',
      'approvals',
      'audit',
      'auth',
      'authz',
      'host-policy',
      'network-policy',
      'service-access',
      'shield',
      'teams',
      'users',
      'vulnerability-scanner',
    ],
  },
  {
    id: 'ai',
    label: 'AI and sandboxes',
    href: '/sandboxes',
    linkLabel: 'Sandboxes',
    scopes: [
      'agent',
      'agents',
      'ai',
      'ai-agent-cli',
      'ai-agents',
      'ai-api-tools',
      'ai-chat',
      'ai-gateway',
      'autofix',
      'mcpb',
      'sandbox',
      'sandbox-providers',
      'skills',
      'workflows',
    ],
  },
  {
    id: 'email',
    label: 'Email',
    href: '/email',
    linkLabel: 'Email',
    scopes: ['email', 'email-inbound'],
  },
  {
    id: 'git',
    label: 'Git',
    href: '/git-providers',
    linkLabel: 'Git',
    scopes: ['git'],
  },
  {
    id: 'nodes',
    label: 'Nodes',
    href: '/settings/nodes',
    linkLabel: 'Nodes',
    scopes: [
      'docker-housekeeping',
      'join',
      'mac-worker',
      'node-agent',
      'nodes',
      'scheduler',
      'workload-plane',
    ],
  },
  {
    id: 'cli',
    label: 'CLI, API and SDKs',
    scopes: ['api', 'blob-sdk', 'cli', 'kv-sdk', 'plugin-sdk', 'sdks'],
  },
  {
    id: 'platform',
    label: 'Installing and updating',
    href: '/settings/version',
    linkLabel: 'Version',
    scopes: [
      'cloud',
      'config',
      'core',
      'install',
      'installer',
      'migrate',
      'migrations',
      'platform',
      'plugins',
      'self-update',
      'serve',
      'server',
      'settings',
      'setup',
      'telemetry',
      'updates',
      'upgrade',
    ],
  },
  {
    id: 'console',
    label: 'Console',
    scopes: ['console', 'maturity', 'web'],
  },
]

/** Changes filed under no scope, or one no area names. */
export const OTHER_AREA: WhatsNewArea = {
  id: 'other',
  label: 'Everything else',
  scopes: [],
}

const AREA_BY_SCOPE: ReadonlyMap<string, WhatsNewArea> = new Map(
  WHATS_NEW_AREAS.flatMap((area) =>
    area.scopes.map((scope) => [scope, area] as const)
  )
)

/**
 * The area a change belongs to. A change filed under several scopes goes
 * with the first that names a part of the product: `otel,web` is about
 * telemetry, shown in the console, not about the console.
 */
export function areaForEntry(entry: Pick<ChangeEntry, 'scopes'>): WhatsNewArea {
  let fallback: WhatsNewArea | undefined
  for (const scope of entry.scopes) {
    const area = AREA_BY_SCOPE.get(scope)
    if (!area) continue
    if (area.id !== 'console') return area
    fallback ??= area
  }
  return fallback ?? OTHER_AREA
}

export interface AreaGroup {
  area: WhatsNewArea
  entries: ChangeEntry[]
}

/** `entries` by area, areas in display order and "Everything else" last. */
export function groupByArea(entries: readonly ChangeEntry[]): AreaGroup[] {
  const byArea = new Map<string, AreaGroup>()
  for (const entry of entries) {
    const area = areaForEntry(entry)
    const group = byArea.get(area.id) ?? { area, entries: [] }
    group.entries.push(entry)
    byArea.set(area.id, group)
  }
  return [...WHATS_NEW_AREAS, OTHER_AREA].flatMap((area) => {
    const group = byArea.get(area.id)
    return group ? [group] : []
  })
}
