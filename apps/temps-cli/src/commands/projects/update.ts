// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { requireProjectSlug } from '../../config/resolve-project.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  getProject,
  getProjectBySlug,
  updateProject,
  updateProjectSettings,
  updateGitSettings,
  updateProjectDeploymentConfig,
} from '../../api/sdk.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { promptText, promptConfirm, promptSelect } from '../../ui/prompts.js'
import { newline, header, icons, json, colors, success, info, warning, error, keyValue } from '../../ui/output.js'
import { fetchPresetSlugs, unknownPresetMessage } from '../../lib/preset-slugs.js'
import { fetchGitConnections, findRepositoryByName } from '../../lib/git-connection.js'
import { MICROCORES_PER_CORE, parseCores, type CpuParseResult } from '../../lib/cpu.js'
import { DEPLOYMENT_CONFIG_EXTRA, GIT_EXTRA, SETTINGS_EXTRA, UPDATE_PROJECT_EXTRA } from './field-flags.js'

export async function updateProjectAction(
  options: { project?: string; name?: string; json?: boolean; yes?: boolean }
): Promise<void> {
  const extra = await UPDATE_PROJECT_EXTRA.read(options)
  await requireAuth()
  await setupClient()

  const resolved = await requireProjectSlug(options.project)

  if (resolved.source !== 'flag') {
    info(`Using project ${colors.bold(resolved.slug)} (from ${resolved.source})`)
  }

  const projectIdOrSlug = resolved.slug

  // Get project first
  const project = await withSpinner('Fetching project...', async () => {
    const id = parseInt(projectIdOrSlug, 10)

    if (!isNaN(id)) {
      const { data, error } = await getProject({
        client,
        path: { id },
      })
      if (error || !data) {
        throw new Error(getErrorMessage(error) ?? `Project "${projectIdOrSlug}" not found`)
      }
      return data
    }

    // Try by slug
    const { data, error } = await getProjectBySlug({
      client,
      path: { slug: projectIdOrSlug },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Project "${projectIdOrSlug}" not found`)
    }
    return data
  })

  // Collect updates - use flags if provided, otherwise prompt (unless --yes)
  let name = options.name

  if (!options.yes) {
    name = name ?? await promptText({
      message: 'Project name',
      default: project.name,
      required: true,
    })
  } else {
    // In automation mode, use provided values or keep existing
    name = name ?? project.name
  }

  const updated = await withSpinner('Updating project...', async () => {
    const { data, error } = await updateProject({
      client,
      path: { id: project.id },
      body: {
        name: name!,
        main_branch: project.main_branch,
        directory: project.directory,
        preset: project.preset ?? 'auto',
        storage_service_ids: [],
        ...extra,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(updated)
    return
  }

  success(`Project "${name}" updated successfully`)
}

export async function updateSettingsAction(
  options: {
    project?: string
    name?: string
    slug?: string
    attackMode?: boolean
    previewEnvs?: boolean
    vulnerabilityScanning?: boolean
    imageRetentionHours?: string
    resetImageRetention?: boolean
    json?: boolean
    yes?: boolean
  }
): Promise<void> {
  const extra = await SETTINGS_EXTRA.read(options)
  // Validate arguments before authenticating or hitting the network, so a
  // typo'd flag fails immediately instead of after a project lookup.
  //
  // Tri-state, matching the PATCH contract: `undefined` leaves the value
  // unchanged, `null` clears the override back to the system default, and a
  // number sets an explicit per-project window.
  let imageRetentionHours: number | null | undefined
  if (options.resetImageRetention && options.imageRetentionHours !== undefined) {
    throw new Error(
      'Pass either --image-retention-hours or --reset-image-retention, not both'
    )
  }
  if (options.resetImageRetention) {
    imageRetentionHours = null
  } else if (options.imageRetentionHours !== undefined) {
    const parsed = Number(options.imageRetentionHours)
    if (!Number.isInteger(parsed) || parsed < 1 || parsed > 8760) {
      throw new Error(
        `--image-retention-hours must be a whole number between 1 and 8760 (got "${options.imageRetentionHours}")`
      )
    }
    imageRetentionHours = parsed
  }

  await requireAuth()
  await setupClient()

  const resolved = await requireProjectSlug(options.project)

  if (resolved.source !== 'flag') {
    info(`Using project ${colors.bold(resolved.slug)} (from ${resolved.source})`)
  }

  const projectIdOrSlug = resolved.slug

  // Get project first
  const project = await withSpinner('Fetching project...', async () => {
    const id = parseInt(projectIdOrSlug, 10)

    if (!isNaN(id)) {
      const { data, error } = await getProject({
        client,
        path: { id },
      })
      if (error || !data) {
        throw new Error(getErrorMessage(error) ?? `Project "${projectIdOrSlug}" not found`)
      }
      return data
    }

    // Try by slug
    const { data, error } = await getProjectBySlug({
      client,
      path: { slug: projectIdOrSlug },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Project "${projectIdOrSlug}" not found`)
    }
    return data
  })

  // Collect settings interactively if not provided via options
  let name = options.name
  let slug = options.slug
  let attackMode = options.attackMode
  let previewEnvs = options.previewEnvs
  let vulnerabilityScanning = options.vulnerabilityScanning

  // Only prompt if no flags provided AND not in automation mode
  if (
    name === undefined &&
    slug === undefined &&
    attackMode === undefined &&
    previewEnvs === undefined &&
    vulnerabilityScanning === undefined &&
    imageRetentionHours === undefined &&
    Object.keys(extra).length === 0 &&
    !options.yes
  ) {
    newline()
    header('Update Project Settings')
    info(`Current settings for "${project.name}"`)
    newline()

    name = await promptText({
      message: 'Project name (display name)',
      default: project.name,
    })

    slug = await promptText({
      message: 'Project slug (URL-friendly identifier)',
      default: project.slug,
    })

    attackMode = await promptConfirm({
      message: 'Enable attack mode (CAPTCHA protection)?',
      default: project.attack_mode ?? false,
    })

    previewEnvs = await promptConfirm({
      message: 'Enable preview environments for branches?',
      default: project.enable_preview_environments ?? false,
    })

    vulnerabilityScanning = await promptConfirm({
      message:
        'Enable vulnerability scanning (Trivy scans of deployed Docker images, post-deploy + daily)?',
      default: project.vulnerability_scanning_enabled ?? false,
    })
  }

  const updated = await withSpinner('Updating project settings...', async () => {
    const { data, error } = await updateProjectSettings({
      client,
      path: { project_id: project.id },
      body: {
        name: name ?? undefined,
        slug: slug ?? undefined,
        attack_mode: attackMode ?? undefined,
        enable_preview_environments: previewEnvs ?? undefined,
        vulnerability_scanning_enabled: vulnerabilityScanning ?? undefined,
        ...extra,
        // Only include the key when the user actually asked to change it —
        // sending `null` unconditionally would silently reset every project
        // to the system default.
        ...(imageRetentionHours !== undefined
          ? { image_retention_hours: imageRetentionHours }
          : {}),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(updated)
    return
  }

  success('Project settings updated successfully')
  // Report what the server persisted, not what was submitted: it trims the name
  // and slugifies the slug, so echoing the request can show a value that was
  // never stored.
  keyValue('Name', updated?.name ?? name ?? project.name)
  keyValue('Slug', updated?.slug ?? slug ?? project.slug)
  keyValue('Attack Mode', attackMode ? colors.success('Enabled') : colors.muted('Disabled'))
  keyValue('Preview Environments', previewEnvs ? colors.success('Enabled') : colors.muted('Disabled'))
  keyValue(
    'Vulnerability Scanning',
    (updated?.vulnerability_scanning_enabled ??
      vulnerabilityScanning ??
      project.vulnerability_scanning_enabled)
      ? colors.success('Enabled')
      : colors.muted('Disabled')
  )

  const effectiveRetention =
    imageRetentionHours !== undefined
      ? imageRetentionHours
      : (updated?.image_retention_hours ?? null)
  keyValue(
    'Image Retention',
    effectiveRetention === null
      ? colors.muted('System default')
      : `${effectiveRetention}h`
  )
  if (effectiveRetention !== null && effectiveRetention < 48) {
    warning(
      `Rollback is only possible while a deployment's image still exists. ` +
        `At ${effectiveRetention}h, deployments older than that can no longer be rolled back to.`
    )
  }
}

export async function updateGitAction(
  options: {
    project?: string
    owner?: string
    repo?: string
    branch?: string
    directory?: string
    preset?: string
    connection?: string
    json?: boolean
    yes?: boolean
  }
): Promise<void> {
  const extra = await GIT_EXTRA.read(options)
  await requireAuth()
  await setupClient()

  const resolved = await requireProjectSlug(options.project)

  if (resolved.source !== 'flag') {
    info(`Using project ${colors.bold(resolved.slug)} (from ${resolved.source})`)
  }

  const projectIdOrSlug = resolved.slug

  // Get project first
  const project = await withSpinner('Fetching project...', async () => {
    const id = parseInt(projectIdOrSlug, 10)

    if (!isNaN(id)) {
      const { data, error } = await getProject({
        client,
        path: { id },
      })
      if (error || !data) {
        throw new Error(getErrorMessage(error) ?? `Project "${projectIdOrSlug}" not found`)
      }
      return data
    }

    // Try by slug
    const { data, error } = await getProjectBySlug({
      client,
      path: { slug: projectIdOrSlug },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Project "${projectIdOrSlug}" not found`)
    }
    return data
  })

  // Collect git settings interactively if not all provided
  let repoOwner = options.owner
  let repoName = options.repo
  let mainBranch = options.branch
  let directory = options.directory
  let preset = options.preset

  // Only prompt if flags are missing AND not in automation mode
  if ((!repoOwner || !repoName || !mainBranch) && !options.yes) {
    newline()
    header('Update Git Settings')
    info(`Current git settings for "${project.name}"`)
    keyValue('Repository', `${project.repo_owner ?? ''}/${project.repo_name ?? ''}`)
    keyValue('Branch', project.main_branch)
    keyValue('Directory', project.directory || '/')
    keyValue('Preset', project.preset || 'auto')
    newline()

    repoOwner = options.owner ?? await promptText({
      message: 'Repository owner',
      default: project.repo_owner ?? '',
      required: true,
    })

    repoName = options.repo ?? await promptText({
      message: 'Repository name',
      default: project.repo_name ?? '',
      required: true,
    })

    mainBranch = options.branch ?? await promptText({
      message: 'Main branch',
      default: project.main_branch,
      required: true,
    })

    directory = options.directory ?? await promptText({
      message: 'Directory (relative path to app)',
      default: project.directory || '',
    })

    if (options.preset) {
      preset = options.preset
    } else {
      // The choices are what the server accepts, not a hard-coded guess.
      const slugs = await fetchPresetSlugs()
      preset = slugs
        ? await promptSelect({
            message: 'Build preset',
            choices: slugs.map((slug) => ({ name: slug, value: slug })),
          })
        : await promptText({ message: 'Build preset slug (see `temps presets list`)', default: project.preset ?? '' })
    }
  } else if (options.yes) {
    // In automation mode, use provided values or keep existing
    repoOwner = repoOwner ?? project.repo_owner ?? ''
    repoName = repoName ?? project.repo_name ?? ''
    mainBranch = mainBranch ?? project.main_branch
    directory = directory ?? project.directory ?? ''
    preset = preset ?? project.preset ?? undefined
  }

  if (options.preset) {
    const problem = unknownPresetMessage(options.preset, await fetchPresetSlugs())
    if (problem) {
      error(problem)
      process.exitCode = 1
      return
    }
  }

  // Resolve the git provider connection — same shape as `projects create`.
  // Without this, repo_owner/repo_name alone give the project text fields
  // pointing at a repo it has no actual clone access to; `deploy` then
  // reports "no git provider connected" even though `projects git`
  // reported success. --connection <id> makes this settable
  // non-interactively; omitting it keeps the project's existing
  // connection untouched (explicit opt-in, never silently cleared).
  let connectionId: number | undefined
  if (options.connection) {
    const connId = parseInt(options.connection, 10)
    if (isNaN(connId)) {
      error(`Invalid connection ID: ${options.connection}`)
      return
    }
    const connections = await fetchGitConnections()
    const connection = connections.find((c) => c.id === connId)
    if (!connection) {
      error(`Git connection with ID ${options.connection} not found.`)
      return
    }
    if (repoOwner && repoName) {
      const repo = await findRepositoryByName(connection.id, repoOwner, repoName)
      if (!repo) {
        error(`Repository "${repoOwner}/${repoName}" not found in connection "${connection.account_name}".`)
        return
      }
    }
    info(`Using git connection: ${connection.account_name}`)
    connectionId = connection.id
  }

  const updated = await withSpinner('Updating git settings...', async () => {
    const { data, error: apiError } = await updateGitSettings({
      client,
      path: { project_id: project.id },
      body: {
        repo_owner: repoOwner!,
        repo_name: repoName!,
        main_branch: mainBranch!,
        directory: directory || '',
        preset: preset || null,
        ...(connectionId !== undefined ? { git_provider_connection_id: connectionId } : {}),
        ...extra,
      },
    })
    if (apiError) {
      throw new Error(getErrorMessage(apiError))
    }
    return data
  })

  if (options.json) {
    json(updated)
    return
  }

  success('Git settings updated successfully')
  keyValue('Repository', `${repoOwner}/${repoName}`)
  keyValue('Branch', mainBranch!)
  keyValue('Directory', directory || '/')
  keyValue('Preset', preset || 'auto')
}

/**
 * Convert a CPU limit given in cores (as `--cpu-limit` and the prompt accept,
 * e.g. `0.5`, `1`, `2`) to the microcores the API stores. Sending the core
 * count unconverted would store `2` as two microcores, and a fractional value
 * such as `0.5` is not a valid integer for the API at all.
 */
export function parseCpuLimitCores(value: string): CpuParseResult {
  return parseCores(value, 'CPU limit')
}

export async function updateConfigAction(
  options: {
    project?: string
    replicas?: string
    cpuLimit?: string
    memoryLimit?: string
    autoDeploy?: boolean
    requestTimeout?: string
    sseIdleTimeout?: string
    websocketIdleTimeout?: string
    json?: boolean
    yes?: boolean
  }
): Promise<void> {
  const extra = await DEPLOYMENT_CONFIG_EXTRA.read(options)
  // Validate a --cpu-limit flag before any network call so a bad value fails
  // fast and non-zero. A value typed at the prompt is checked further down.
  if (options.cpuLimit) {
    const parsed = parseCpuLimitCores(options.cpuLimit)
    if ('error' in parsed) {
      error(parsed.error)
      process.exitCode = 1
      return
    }
  }

  await requireAuth()
  await setupClient()

  const resolved = await requireProjectSlug(options.project)

  if (resolved.source !== 'flag') {
    info(`Using project ${colors.bold(resolved.slug)} (from ${resolved.source})`)
  }

  const projectIdOrSlug = resolved.slug

  // Get project first
  const project = await withSpinner('Fetching project...', async () => {
    const id = parseInt(projectIdOrSlug, 10)

    if (!isNaN(id)) {
      const { data, error } = await getProject({
        client,
        path: { id },
      })
      if (error || !data) {
        throw new Error(getErrorMessage(error) ?? `Project "${projectIdOrSlug}" not found`)
      }
      return data
    }

    // Try by slug
    const { data, error } = await getProjectBySlug({
      client,
      path: { slug: projectIdOrSlug },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? `Project "${projectIdOrSlug}" not found`)
    }
    return data
  })

  // Collect deployment config interactively if not provided
  let replicas = options.replicas ? parseInt(options.replicas, 10) : undefined
  let cpuLimitInput = options.cpuLimit
  let memoryLimit = options.memoryLimit ? parseInt(options.memoryLimit, 10) : undefined
  let autoDeploy = options.autoDeploy
  const requestTimeoutSeconds = options.requestTimeout ? parseInt(options.requestTimeout, 10) : undefined
  const sseIdleTimeoutSeconds = options.sseIdleTimeout ? parseInt(options.sseIdleTimeout, 10) : undefined
  const websocketIdleTimeoutSeconds = options.websocketIdleTimeout
    ? parseInt(options.websocketIdleTimeout, 10)
    : undefined

  // Only prompt if no flags provided AND not in automation mode
  if (
    replicas === undefined &&
    !cpuLimitInput &&
    memoryLimit === undefined &&
    autoDeploy === undefined &&
    requestTimeoutSeconds === undefined &&
    sseIdleTimeoutSeconds === undefined &&
    websocketIdleTimeoutSeconds === undefined &&
    Object.keys(extra).length === 0 &&
    !options.yes
  ) {
    newline()
    header('Update Deployment Configuration')
    info(`Deployment config for "${project.name}"`)
    newline()

    const replicasStr = await promptText({
      message: 'Number of replicas',
      default: '1',
    })
    replicas = parseInt(replicasStr, 10)

    const cpuLimitStr = await promptText({
      message: 'CPU limit (cores, e.g., 0.5, 1, 2)',
      default: '1',
    })
    cpuLimitInput = cpuLimitStr

    const memoryLimitStr = await promptText({
      message: 'Memory limit (MB)',
      default: '512',
    })
    memoryLimit = parseInt(memoryLimitStr, 10)

    autoDeploy = await promptConfirm({
      message: 'Enable automatic deployments on push?',
      default: true,
    })
  }

  let cpuLimitMicrocores: number | undefined
  if (cpuLimitInput) {
    const parsed = parseCpuLimitCores(cpuLimitInput)
    if ('error' in parsed) {
      error(parsed.error)
      process.exitCode = 1
      return
    }
    cpuLimitMicrocores = parsed.microcores
  }

  const updated = await withSpinner('Updating deployment configuration...', async () => {
    const { data, error } = await updateProjectDeploymentConfig({
      client,
      path: { project_id: project.id },
      body: {
        replicas: replicas ?? undefined,
        cpuLimit: cpuLimitMicrocores,
        memoryLimit: memoryLimit ?? undefined,
        automaticDeploy: autoDeploy ?? undefined,
        requestTimeoutSeconds: requestTimeoutSeconds ?? undefined,
        sseIdleTimeoutSeconds: sseIdleTimeoutSeconds ?? undefined,
        websocketIdleTimeoutSeconds: websocketIdleTimeoutSeconds ?? undefined,
        ...extra,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(updated)
    return
  }

  success('Deployment configuration updated successfully')
  if (replicas !== undefined) keyValue('Replicas', replicas)
  if (cpuLimitMicrocores !== undefined) {
    keyValue('CPU Limit', `${cpuLimitMicrocores / MICROCORES_PER_CORE} cores`)
  }
  if (memoryLimit !== undefined) keyValue('Memory Limit', `${memoryLimit} MB`)
  if (autoDeploy !== undefined) keyValue('Auto Deploy', autoDeploy ? colors.success('Enabled') : colors.muted('Disabled'))
  if (requestTimeoutSeconds !== undefined) keyValue('Request Timeout', `${requestTimeoutSeconds}s`)
  if (sseIdleTimeoutSeconds !== undefined) keyValue('SSE Idle Timeout', `${sseIdleTimeoutSeconds}s`)
  if (websocketIdleTimeoutSeconds !== undefined) keyValue('WebSocket Idle Timeout', `${websocketIdleTimeoutSeconds}s`)
}
