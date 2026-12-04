// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getPluginServices } from '@/api/client/sdk.gen'
import type {
  AccessDifference,
  PluginServicesResponse,
  PluginTier,
  ServicePluginResponse,
} from '@/api/client/types.gen'
import type { StatusTone } from '@temps-sdk/ds'
import {
  pluginApiPermissionLabel,
  pluginPermissionLabels,
} from './plugin-grants'

/** The most plugins the server answers in one page. */
const SERVICES_PAGE_SIZE = 100

/**
 * Every plugin that runs as a service, read a page at a time.
 *
 * The settings page shows each plugin next to the service it runs as, so it
 * needs them all; the server answers at most a page per request.
 */
export async function everyPluginService(): Promise<PluginServicesResponse> {
  const read = async (page: number) =>
    (
      await getPluginServices({
        query: { page, page_size: SERVICES_PAGE_SIZE },
        throwOnError: true,
      })
    ).data
  const first = await read(1)
  // By name: a plugin added or removed between two pages moves the ones
  // after it, and none is listed twice for that.
  const plugins = new Map(first.plugins.map((plugin) => [plugin.name, plugin]))
  // Read until what the first page counted has been served, or a page
  // comes back empty. Every page serves at least one plugin, so a list that
  // keeps changing under the reader cannot keep it reading: the total is
  // not read again.
  let served = first.plugins.length
  for (let page = 2; served < first.total; page++) {
    const next = await read(page)
    if (next.plugins.length === 0) break
    served += next.plugins.length
    for (const plugin of next.plugins) plugins.set(plugin.name, plugin)
  }
  return { ...first, plugins: [...plugins.values()], total: plugins.size }
}

/**
 * The plugin `name` among the plugins that run as services, asked for by
 * name so it is found wherever it sorts in the list.
 */
export async function pluginServiceNamed(
  name: string
): Promise<PluginServicesResponse> {
  return (await getPluginServices({ query: { name }, throwOnError: true })).data
}

/** What the console says about a plugin that runs as a Temps service. */
export function servicePluginSummary(plugin: ServicePluginResponse): {
  tone: StatusTone
  label: string
  detail: string
} {
  switch (plugin.state) {
    case 'running':
      return {
        tone: 'ok',
        label: 'Running',
        detail: "Temps is connected to the service's running deployment.",
      }
    case 'asleep':
      return {
        tone: 'idle',
        label: 'Stopped while idle',
        detail:
          plugin.detail ??
          'The service stops when idle and starts again on the next request to the plugin.',
      }
    case 'update_waiting':
      return {
        tone: 'warn',
        label: 'Update waiting',
        detail:
          plugin.detail ??
          'The service runs a build that was not approved. The plugin stays disconnected until the update is approved.',
      }
    case 'disabled':
      return {
        tone: 'idle',
        label: 'Disabled',
        detail:
          plugin.detail ??
          'An administrator disabled this plugin. Temps sends it nothing and takes no calls from it until it is enabled.',
      }
    case 'unavailable':
      return {
        tone: 'error',
        label: 'Unavailable',
        detail:
          plugin.detail ??
          'Temps is not connected to the service this plugin runs as.',
      }
  }
}

/** The page of the service a plugin runs as, while that service exists. */
export function servicePluginPath(
  plugin: ServicePluginResponse
): string | undefined {
  return plugin.service_slug ? `/projects/${plugin.service_slug}` : undefined
}

/** Where a plugin's service links the databases the plugin keeps its data in. */
export function servicePluginStoragePath(
  plugin: ServicePluginResponse
): string | undefined {
  return plugin.service_slug
    ? `/projects/${plugin.service_slug}/storage`
    : undefined
}

/** Where the limits of a plugin's service are changed. */
export function servicePluginLimitsPath(
  plugin: ServicePluginResponse
): string | undefined {
  return plugin.service_slug
    ? `/projects/${plugin.service_slug}/environments`
    : undefined
}

/**
 * The memory and CPU a plugin's container is limited to, in words. `capped`
 * is false when memory has no limit: such a plugin can use all the memory of
 * the server.
 */
export function pluginLimitsSummary(
  limits: NonNullable<ServicePluginResponse['resource_limits']>
): { memory: string; cpu: string; capped: boolean } {
  const megabytes = limits.memory_limit_mb
  const microcores = limits.cpu_limit_microcores
  // 1,000,000 microcores are one core; trailing zeros say nothing.
  const cores =
    microcores == null ? null : Number((microcores / 1_000_000).toFixed(2))
  return {
    memory:
      megabytes == null
        ? 'Memory not capped'
        : megabytes >= 1024 && megabytes % 1024 === 0
          ? `Memory ${megabytes / 1024} GB`
          : `Memory ${megabytes} MB`,
    cpu:
      cores == null
        ? 'CPU not capped'
        : `CPU ${cores} ${cores === 1 ? 'core' : 'cores'}`,
    capped: megabytes != null,
  }
}

/** What a plugin's tier is called and what it means for what it can reach. */
export function pluginTierSummary(tier: PluginTier): {
  label: string
  detail: string
} {
  switch (tier) {
    case 'verified':
      return {
        label: 'Verified',
        detail:
          'From the signed registry and reviewed. It may be given more than a community plugin.',
      }
    case 'community':
      return {
        label: 'Community',
        detail:
          "Runs in its own container. It is never given Temps's database or data folder, and reaches Temps only with the permissions you grant.",
      }
  }
}

/** The service plugins an administrator has to act on, with the reason. */
export function servicePluginsNeedingAttention(
  plugins: ServicePluginResponse[]
): ServicePluginResponse[] {
  return plugins.filter((plugin) => plugin.state === 'unavailable')
}

/** The service plugins whose new build waits for an administrator. */
export function servicePluginsWithUpdate(
  plugins: ServicePluginResponse[]
): ServicePluginResponse[] {
  return plugins.filter((plugin) => plugin.pending_update != null)
}

/** One kind of access an update asks for, with what exactly. */
export type PluginUpdateRequest = { title: string; items: string[] }

/**
 * What an update asks for beyond the approved build, in the words the
 * permission screen uses. Empty when it asks for nothing more.
 */
export function pluginUpdateRequests(
  difference: AccessDifference
): PluginUpdateRequest[] {
  const capabilityLabels: Record<string, string> = {
    api_read: 'Read through the Temps API',
    api_write: 'Change things through the Temps API',
  }
  const groups: PluginUpdateRequest[] = [
    {
      title: 'New permissions it asks for',
      items: difference.added_permissions.map(
        (permission) => pluginPermissionLabels[permission].label
      ),
    },
    {
      title: 'New data it asks to read',
      items: difference.added_api_permissions.map(({ permission, reason }) =>
        !reason?.trim()
          ? pluginApiPermissionLabel(permission)
          : `${pluginApiPermissionLabel(permission)}: ${reason}`
      ),
    },
    {
      title: 'New kinds of API calls it intends to make',
      items: difference.added_capabilities.map(
        (capability) => capabilityLabels[capability] ?? capability
      ),
    },
    {
      title: 'New routes open without signing in',
      items: difference.added_public_paths,
    },
    {
      title: 'New events it listens for',
      items: difference.added_events,
    },
  ]
  return groups.filter((group) => group.items.length > 0)
}

/** "1.0.0 → 1.1.0", or just the new version when the old one is unknown. */
export function pluginUpdateVersions(difference: AccessDifference): string {
  if (!difference.version_from) return `v${difference.version_to}`
  if (difference.version_from === difference.version_to)
    return `v${difference.version_to} (same version, new build)`
  return `v${difference.version_from} → v${difference.version_to}`
}

/** The server's reason for refusing a service, from its problem details. */
export function addServiceFailure(error: unknown): string {
  if (error && typeof error === 'object') {
    const problem = error as { detail?: unknown; title?: unknown }
    if (typeof problem.detail === 'string' && problem.detail !== '')
      return problem.detail
    if (typeof problem.title === 'string' && problem.title !== '')
      return problem.title
  }
  return 'The service could not be added as a plugin.'
}
