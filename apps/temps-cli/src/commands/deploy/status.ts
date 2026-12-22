// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { setupClient, client } from '../../lib/api-client.js'
import { requireProjectSlug } from '../../config/resolve-project.js'
import { getDeployment, getProjectBySlug } from '../../api/sdk.gen.js'
import type { DeploymentResponse } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, icons, json, colors, info, formatDate } from '../../ui/output.js'
import { detailsTable, statusBadge } from '../../ui/table.js'

interface StatusOptions {
  project?: string
  deploymentId?: string
  json?: boolean
}

export async function status(options: StatusOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const resolved = await requireProjectSlug(options.project)

  if (resolved.source !== 'flag') {
    info(`Using project ${colors.bold(resolved.slug)} (from ${resolved.source})`)
  }

  if (!options.deploymentId) {
    throw new Error('Deployment ID is required. Use: temps deployments status --deployment-id <id>')
  }

  // Get project ID from slug
  const { data: projectData, error: projectError } = await getProjectBySlug({
    client,
    path: { slug: resolved.slug },
  })

  if (projectError || !projectData) {
    throw new Error(`Project "${resolved.slug}" not found`)
  }

  const projectId = projectData.id
  const depId = parseInt(options.deploymentId, 10)

  if (isNaN(depId)) {
    throw new Error('Invalid deployment ID')
  }

  const deployment = await withSpinner('Fetching deployment status...', async () => {
    const { data, error } = await getDeployment({
      client,
      path: { project_id: projectId, deployment_id: depId },
    })

    if (error || !data) {
      throw new Error(`Deployment #${depId} not found`)
    }

    return data
  })

  if (options.json) {
    json(deployment)
    return
  }

  newline()
  header(`${icons.rocket} Deployment #${deployment.id}`)

  const duration =
    deployment.started_at && deployment.finished_at
      ? calculateDuration(deployment.started_at, deployment.finished_at)
      : deployment.started_at
        ? 'In progress...'
        : 'Not started'

  detailsTable({
    Project: `Project ID ${deployment.project_id}`,
    Environment: deployment.environment?.name ?? 'unknown',
    Status: statusBadge(deployment.status),
    Branch: deployment.branch ?? '-',
    Commit: deployment.commit_hash?.substring(0, 7) ?? '-',
    Message: deployment.commit_message ?? '-',
    ...imageRows(deployment),
    Duration: duration,
    URL: deployment.url ?? '-',
    Created: formatDate(deployment.created_at),
    Started: deployment.started_at ? formatDate(deployment.started_at) : '-',
    Finished: deployment.finished_at ? formatDate(deployment.finished_at) : '-',
  })

  const serviceUrls = deployment.environment?.service_urls ?? []
  if (serviceUrls.length > 0) {
    newline()
    console.log(colors.bold('Service URLs'))
    for (const route of serviceUrls) {
      console.log(`  ${colors.muted(`${route.service}:${route.port}`)}  ${route.url}`)
    }
  }

  if (deployment.failure) {
    newline()
    console.log(
      colors.error(
        `Failed in ${deployment.failure.stage} stage: ${deployment.failure.title} (${deployment.failure.code})`
      )
    )
    console.log(`${colors.bold('How to fix:')} ${deployment.failure.remediation}`)
  }

  if (deployment.cancelled_reason) {
    newline()
    const label = deployment.status === 'failed' ? 'Error' : 'Cancelled'
    console.log(colors.error(`${label}: ${deployment.cancelled_reason}`))
  }

  newline()
}

/**
 * The registry image a deployment was asked to run and the digest it runs.
 * Nothing for an image built or uploaded on the server.
 */
export function imageRows(
  deployment: Pick<DeploymentResponse, 'metadata' | 'resolved_image' | 'image_digest'>
): Record<string, string> {
  const image = deployment.metadata?.externalImageRef ?? deployment.resolved_image
  if (!image || !deployment.image_digest) return {}
  return { Image: image, Digest: deployment.image_digest }
}

/** The time between two ISO 8601 instants, as "Xm Ys" or "Ys". */
export function calculateDuration(start: string, end: string): string {
  const diffMs = Date.parse(end) - Date.parse(start)
  const seconds = Math.floor(diffMs / 1000)
  const minutes = Math.floor(seconds / 60)

  if (minutes > 0) {
    return `${minutes}m ${seconds % 60}s`
  }
  return `${seconds}s`
}
