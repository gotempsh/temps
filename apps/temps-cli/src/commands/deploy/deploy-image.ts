// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth, config, credentials } from '../../config/store.js'
import { setupClient, normalizeApiUrl } from '../../lib/api-client.js'
import { markDeploymentResult, watchDeployment } from '../../lib/deployment-watcher.jsx'
import { promptText } from '../../ui/prompts.js'
import {
  startSpinner,
  succeedSpinner,
  failSpinner,
} from '../../ui/spinner.js'
import {
  success,
  info,
  newline,
  icons,
  colors,
  box,
  failure,
} from '../../ui/output.js'
import { parseIntegerFlag } from '../../lib/command-kit.js'
import { ValidationError } from '../../utils/errors.js'
import { resolveDeployTarget } from './target.js'

interface DeployImageOptions {
  image: string
  project?: string
  environment?: string
  environmentId?: string
  wait?: boolean
  yes?: boolean
  metadata?: string
  healthCheckPath?: string
  timeout?: string
  externalImageId?: string
  claimLocal?: boolean
}

/**
 * Trims and validates `--health-check-path`. Throws with the user-facing
 * message when the path doesn't start with "/" — sending a relative path to
 * the API would silently misconfigure the uptime monitor.
 */
export function validateHealthCheckPath(path: string): string {
  const trimmed = path.trim()
  if (!trimmed.startsWith('/')) {
    throw new Error('--health-check-path must start with "/" (e.g. /api/healthz)')
  }
  return trimmed
}

export async function deployImage(options: DeployImageOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const externalImageId =
    options.externalImageId === undefined ? undefined : parseIntegerFlag(options.externalImageId, '--external-image-id', 1)
  if (externalImageId !== undefined && options.image) {
    throw new ValidationError('--image and --external-image-id name the image twice; pass one')
  }
  if (options.claimLocal && externalImageId !== undefined) {
    throw new ValidationError('--claim-local takes an image on the host by --image, not a registered --external-image-id')
  }

  newline()

  // Get image reference
  let imageRef = options.image

  if (!imageRef && externalImageId === undefined && !options.yes) {
    imageRef = await promptText({
      message: 'Docker image reference',
      default: '',
      validate: (value) => {
        if (!value || value.trim() === '') {
          return 'Image reference is required'
        }
        return true
      },
    })
  }

  if (!imageRef && externalImageId === undefined) {
    failure('No image specified')
    info('Use: temps deploy image --image <image-ref> (or --external-image-id <id>)')
    return
  }

  // Resolve project
  const target = await resolveDeployTarget(options, 'deploy:image')
  if (!target) return
  const { projectId, projectName, projectSlug, environmentId, environmentName } = target

  // Show deployment preview
  newline()
  box(
    `Project: ${colors.bold(projectName)}\n` +
      `Environment: ${colors.bold(environmentName)}\n` +
      `Image: ${colors.bold(imageRef ?? `registered image ${externalImageId}`)}`,
    `${icons.rocket} Docker Image Deployment`
  )
  newline()

  // Trigger deployment
  startSpinner('Starting deployment...')

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()

  try {
    // api-coverage: POST /projects/{project_id}/environments/{environment_id}/deploy/image
    const deployUrl = `${apiUrl}/projects/${projectId}/environments/${environmentId}/deploy/image`

    const deployBody: Record<string, unknown> = {
      ...(imageRef && { image_ref: imageRef }),
      ...(externalImageId !== undefined && { external_image_id: externalImageId }),
      ...(options.claimLocal && { claim_local: true }),
    }

    if (options.metadata) {
      try {
        deployBody.metadata = JSON.parse(options.metadata)
      } catch {
        failSpinner('Invalid metadata JSON')
        return
      }
    }

    if (options.healthCheckPath) {
      try {
        deployBody.health_check_path = validateHealthCheckPath(options.healthCheckPath)
      } catch (err) {
        failSpinner(err instanceof Error ? err.message : String(err))
        return
      }
    }

    const deployResponse = await fetch(deployUrl, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${apiKey}`,
        'Content-Type': 'application/json',
      },
      body: JSON.stringify(deployBody),
    })

    const deployResponseText = await deployResponse.text()

    if (!deployResponse.ok) {
      failSpinner(`Deployment failed: ${deployResponse.status}`)
      info(`URL: ${deployUrl}`)
      failure(`Response: ${deployResponseText}`)
      return
    }

    let deployment: { id: number; slug: string }
    try {
      deployment = JSON.parse(deployResponseText) as { id: number; slug: string }
    } catch (parseErr) {
      failSpinner('Failed to parse deployment response')
      info(`URL: ${deployUrl}`)
      failure(`Response: ${deployResponseText}`)
      return
    }
    succeedSpinner(`Deployment started: ${deployment.slug}`)

    // Wait for completion if requested
    if (options.wait !== false) {
      const result = await watchDeployment({
        projectId,
        deploymentId: deployment.id,
        timeoutSecs: parseInt(options.timeout || '300', 10),
        projectName: projectSlug,
      })

      markDeploymentResult(result)
    } else {
      newline()
      info('Deployment running in background')
      info(`Check status with: temps deployments status --project ${projectName} --deployment-id ${deployment.id}`)
      newline()
      success('Docker image deployment initiated successfully!')
      newline()
    }
  } catch (err) {
    failSpinner('Deployment failed')
    throw err
  }
}
