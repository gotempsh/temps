// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth, config, credentials } from '../../config/store.js'
import { setupClient, client, normalizeApiUrl } from '../../lib/api-client.js'
import { resolveProjectSlug } from '../../config/resolve-project.js'
import { watchDeployment } from '../../lib/deployment-watcher.jsx'
import { getProjectBySlug, getProject, getEnvironments } from '../../api/sdk.gen.js'
import type { EnvironmentResponse } from '../../api/types.gen.js'
import { promptSelect, promptText } from '../../ui/prompts.js'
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
import { environmentNotFound } from './environment-not-found.js'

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
 * The environments API is expected to return an array, but has been observed
 * wrapped in `{ data: [...] }` or `{ environments: [...] }`. Normalizing here
 * means a wrapper-format response doesn't get silently treated as "no
 * environments" (which would then force production-or-first fallback).
 */
export function normalizeEnvironmentsResponse(envData: unknown): EnvironmentResponse[] {
  if (Array.isArray(envData)) {
    return envData as EnvironmentResponse[]
  }
  if (envData && typeof envData === 'object') {
    const wrapped = envData as Record<string, unknown>
    if (Array.isArray(wrapped.data)) {
      return wrapped.data as EnvironmentResponse[]
    }
    if (Array.isArray(wrapped.environments)) {
      return wrapped.environments as EnvironmentResponse[]
    }
  }
  return []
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
  const resolved = await resolveProjectSlug(options.project)

  if (!resolved) {
    failure('No project specified')
    info('Use: bunx @temps-sdk/cli deploy:image --project <slug>')
    info('Or link this directory: bunx @temps-sdk/cli link <slug>')
    return
  }

  const projectName = resolved.slug

  if (resolved.source !== 'flag') {
    info(`Using project ${colors.bold(projectName)} (from ${resolved.source})`)
  }

  // Fetch project details
  startSpinner('Fetching project details...')

  let projectData: { id: number; name: string; slug: string }
  let environments: EnvironmentResponse[] = []

  try {
    // Check if projectName is a numeric ID
    const isNumericId = /^\d+$/.test(projectName)

    if (isNumericId) {
      // Fetch by numeric ID
      const result = await getProject({
        client,
        path: { id: parseInt(projectName, 10) },
      })

      if (result.error || !result.data) {
        failSpinner(`Project with ID "${projectName}" not found`)
        info(`Debug: ${JSON.stringify(result)}`)
        return
      }

      // Handle potential wrapped response
      const responseData = result.data as Record<string, unknown>
      if (responseData.id !== undefined) {
        projectData = result.data as { id: number; name: string; slug: string }
      } else if (responseData.data && typeof responseData.data === 'object') {
        projectData = responseData.data as { id: number; name: string; slug: string }
      } else {
        failSpinner(`Unexpected project response format`)
        info(`Debug: ${JSON.stringify(result.data)}`)
        return
      }
    } else {
      // Fetch by slug
      const { data, error } = await getProjectBySlug({
        client,
        path: { slug: projectName },
      })

      if (error || !data) {
        failSpinner(`Project "${projectName}" not found`)
        return
      }

      projectData = data
    }

    succeedSpinner(`Found project: ${projectData.name || projectData.slug}`)

    // Fetch environments
    const { data: envData } = await getEnvironments({
      client,
      path: { project_id: projectData.id },
    })

    environments = normalizeEnvironmentsResponse(envData)
  } catch (err) {
    failSpinner('Failed to fetch project')
    throw err
  }

  // Get environment
  let environmentId: number | undefined
  let environmentName = options.environment || 'production'

  // If environment ID is specified directly, use it without lookup
  if (options.environmentId) {
    environmentId = parseInt(options.environmentId, 10)
    // Try to find the name from environments list if available
    if (environments.length > 0) {
      const env = environments.find((e) => e.id === environmentId)
      if (env) {
        environmentName = env.name
      }
    } else {
      environmentName = `Environment #${environmentId}`
    }
  } else if (environments.length > 0) {
    if (options.environment) {
      // Find by name
      const env = environments.find((e) => e.name === options.environment)
      if (env) {
        environmentId = env.id
        environmentName = env.name
      }
    } else if (!options.yes) {
      // Interactive: prompt for environment selection
      const selectedEnv = await promptSelect({
        message: 'Select environment',
        choices: environments.map((env) => ({
          name: env.name,
          value: String(env.id),
          description: env.is_preview ? 'Preview environment' : undefined,
        })),
        default: String(
          environments.find((e) => e.name === 'production')?.id ??
            environments[0]?.id ??
            ''
        ),
      })
      environmentId = parseInt(selectedEnv, 10)
      environmentName =
        environments.find((e) => e.id === environmentId)?.name ?? 'production'
    } else {
      // Non-interactive: use production or first environment
      const prodEnv = environments.find((e) => e.name === 'production')
      if (prodEnv) {
        environmentId = prodEnv.id
        environmentName = prodEnv.name
      } else if (environments[0]) {
        environmentId = environments[0].id
        environmentName = environments[0].name
      }
    }
  } else if (!options.environmentId) {
    failure('No environments found for this project')
    info('Create an environment first or specify --environment-id directly')
    return
  }

  if (options.environment && !options.environmentId && environments.length > 0 && environmentId === undefined) {
    failure(environmentNotFound(options.environment, projectName, environments))
    return
  }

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
    const deployUrl = `${apiUrl}/projects/${projectData.id}/environments/${environmentId}/deploy/image`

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
        projectId: projectData.id,
        deploymentId: deployment.id,
        timeoutSecs: parseInt(options.timeout || '300', 10),
        projectName,
      })

      if (!result.success) {
        // Exit with error code for CI/CD
        process.exitCode = 1
      }
    } else {
      newline()
      info('Deployment running in background')
      info(`Check status with: temps deployments list --project ${projectName}`)
      newline()
      success('Docker image deployment initiated successfully!')
      newline()
    }
  } catch (err) {
    failSpinner('Deployment failed')
    throw err
  }
}
