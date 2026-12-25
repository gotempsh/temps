// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getWebUrl } from '../../lib/api-client.js'
import {
  environmentReachLabel,
  environmentReachUrl,
  isOnServerComputer,
} from '../../lib/reachability-warning.js'
import { requireProjectSlug } from '../../config/resolve-project.js'
import {
  getProjectBySlug,
  getEnvironments,
  getEnvironmentReachability,
  getLastDeployment,
  listContainers,
} from '../../api/sdk.gen.js'
import type { EnvironmentReachability, EnvironmentResponse, ProjectResponse } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { statusBadge } from '../../ui/table.js'
import {
  newline,
  header,
  icons,
  colors,
  keyValue,
  json as jsonOutput,
  formatRelativeTime,
} from '../../ui/output.js'

interface StatusOptions {
  project?: string
  environment?: string
  json?: boolean
}

export function filterEnvironments(
  environments: EnvironmentResponse[],
  filter: string | undefined
): EnvironmentResponse[] {
  if (!filter) return environments
  return environments.filter(
    e => e.name.toLowerCase() === filter.toLowerCase() || e.slug === filter
  )
}

export function buildStatusJson(
  project: Pick<ProjectResponse, 'id' | 'name' | 'slug' | 'main_branch'>,
  environments: Pick<EnvironmentResponse, 'id' | 'name' | 'slug' | 'main_url' | 'is_preview'>[]
): Record<string, unknown> {
  return {
    project: {
      id: project.id,
      name: project.name,
      slug: project.slug,
      main_branch: project.main_branch,
    },
    environments: environments.map(e => ({
      id: e.id,
      name: e.name,
      slug: e.slug,
      url: e.main_url,
      is_preview: e.is_preview,
    })),
  }
}

/** The URL and Access lines, both about the same address. */
export function environmentAccess(
  mainUrl: string | null | undefined,
  reach: Pick<EnvironmentReachability, 'addresses' | 'primary_address'> | undefined,
  onServer: boolean
): { url: string | null; label: string | null } {
  if (!reach) return { url: mainUrl || null, label: null }
  return {
    url: environmentReachUrl(reach, mainUrl ?? '') || null,
    label: environmentReachLabel(reach.addresses, onServer),
  }
}

export function countRunningContainers(containers: { status?: string | null }[]): number {
  return containers.filter(c => c.status?.toLowerCase() === 'running').length
}

async function status(projectArg: string | undefined, options: StatusOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await requireProjectSlug(projectArg ?? options.project)

  const projectData = await withSpinner('Fetching project status...', async () => {
    const { data, error } = await getProjectBySlug({
      client,
      path: { slug: resolved.slug },
    })
    if (error || !data) {
      throw new Error(`Project "${resolved.slug}" not found`)
    }
    return data
  })

  // Fetch environments
  const { data: environments } = await getEnvironments({
    client,
    path: { project_id: projectData.id },
  })
  const envList = environments ?? []

  // Filter environments if specified
  const targetEnvs = filterEnvironments(envList, options.environment)

  if (options.json) {
    jsonOutput(buildStatusJson(projectData, targetEnvs))
    return
  }

  newline()
  header(`${icons.folder} ${projectData.name}`)
  keyValue('Slug', projectData.slug)
  keyValue('Branch', projectData.main_branch ?? 'main')
  if (resolved.source !== 'flag') {
    keyValue('Source', colors.muted(resolved.source))
  }

  if (targetEnvs.length === 0) {
    newline()
    if (options.environment) {
      console.log(colors.warning(`  Environment "${options.environment}" not found`))
    } else {
      console.log(colors.muted('  No environments configured'))
    }
    newline()
    return
  }

  for (const env of targetEnvs) {
    newline()
    console.log(colors.muted('─'.repeat(50)))
    console.log(`  ${colors.bold(env.name)} ${env.is_preview ? colors.muted('(preview)') : ''}`)
    console.log(colors.muted('─'.repeat(50)))

    // Fetch last deployment for this environment
    try {
      const { data: lastDeployment } = await getLastDeployment({
        client,
        path: { id: projectData.id },
      })
      // `deployment` is null until the project's first deploy.
      const deployment = lastDeployment?.deployment

      if (deployment && deployment.environment_id === env.id) {
        keyValue('  Status', statusBadge(deployment.status))
        keyValue(
          '  Last Deploy',
          `#${deployment.id} - ${deployment.commit_hash?.substring(0, 7) ?? '-'} - ${formatRelativeTime(deployment.created_at)}`
        )
      } else {
        keyValue('  Status', colors.muted('no deployments'))
      }
    } catch {
      keyValue('  Status', colors.muted('unable to fetch'))
    }

    // Asked before the URL is printed: the address that opens may not be the
    // stored one. Without an answer (the server did not judge it, or this
    // account may not ask) the stored URL stands and nothing is claimed.
    const reach = env.current_deployment_id
      ? await getEnvironmentReachability({
          client,
          path: { project_id: projectData.id, environment_id: env.id },
        }).then(
          ({ data }) => data,
          () => undefined
        )
      : undefined
    const access = environmentAccess(env.main_url, reach, isOnServerComputer(getWebUrl()))
    if (access.url) keyValue('  URL', colors.primary(access.url))
    if (access.label) keyValue('  Access', access.label)

    // Fetch container status
    try {
      const { data: containerData } = await listContainers({
        client,
        path: { project_id: projectData.id, environment_id: env.id },
      })
      if (containerData && containerData.containers.length > 0) {
        const running = countRunningContainers(containerData.containers)
        keyValue('  Containers', `${running}/${containerData.containers.length} running`)
      }
    } catch {
      // Container info is optional
    }
  }

  newline()
}

export function registerStatusCommand(program: Command): void {
  program
    .command('status [project]')
    .description('Show project deployment status')
    .option('-p, --project <project>', 'Project slug')
    .option('-e, --environment <env>', 'Filter by environment')
    .option('--json', 'Output in JSON format')
    .action((projectArg, opts) => {
      if (projectArg && !opts.project) {
        opts.project = projectArg
      }
      return status(projectArg, opts)
    })
}
