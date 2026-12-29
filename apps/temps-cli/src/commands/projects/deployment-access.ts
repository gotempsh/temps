// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { requireProjectSlug } from '../../config/resolve-project.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  getDeploymentApiAccess,
  getProject,
  getProjectBySlug,
  setDeploymentApiAccess,
} from '../../api/sdk.gen.js'
import type {
  DeploymentApiAccess,
  DeploymentApiAccessResponse,
  DeploymentApiFeature,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { promptConfirm } from '../../ui/prompts.js'
import { cancelled, colors, info, json, keyValue, newline, success, warning } from '../../ui/output.js'

const CLI = 'bunx @temps-sdk/cli'

const MODES: readonly DeploymentApiAccess[] = ['none', 'features', 'full']
const FEATURES: readonly DeploymentApiFeature[] = [
  'visitors',
  'analytics',
  'email',
  'ai',
  'flags',
  'kv',
  'blob',
  'source_maps',
]

interface DeploymentAccessOptions {
  project?: string
  mode?: string
  features?: string
  json?: boolean
  yes?: boolean
}

/** The change the flags ask for, or `null` when they ask for none. */
export function parseAccess(
  options: Pick<DeploymentAccessOptions, 'mode' | 'features'>
): { mode: DeploymentApiAccess; features: DeploymentApiFeature[] } | null {
  if (options.mode === undefined && options.features === undefined) return null
  const features = [
    ...new Set(
      (options.features ?? '')
        .split(',')
        .map((name) => name.trim().toLowerCase())
        .filter(Boolean)
    ),
  ]
  const unknown = features.filter((name) => !(FEATURES as readonly string[]).includes(name))
  if (unknown.length > 0) {
    throw new Error(`Unknown feature ${unknown.join(', ')}; use ${FEATURES.join(', ')}`)
  }
  // `--features` alone says which choice it belongs to.
  const mode = options.mode?.trim().toLowerCase() ?? 'features'
  if (!(MODES as readonly string[]).includes(mode)) {
    throw new Error(`"${options.mode}" is not an access mode; use one of ${MODES.join(', ')}`)
  }
  if (mode === 'features' && features.length === 0) {
    throw new Error(`List what the project's apps use, e.g. --features flags,email (${FEATURES.join(', ')})`)
  }
  if (mode !== 'features' && features.length > 0) {
    throw new Error('--features applies only to --mode features')
  }
  return { mode: mode as DeploymentApiAccess, features: features as DeploymentApiFeature[] }
}

/**
 * What `projects create --api-access` asks for: `none`, `full`, or the
 * features the apps use.
 */
export function parseApiAccess(value: string): { mode: DeploymentApiAccess; features: DeploymentApiFeature[] } {
  const mode = value.trim().toLowerCase()
  const access = parseAccess(mode === 'none' || mode === 'full' ? { mode } : { features: value })
  if (!access) throw new Error(`Use none, full or a list of features: ${FEATURES.join(', ')}`)
  return access
}

/** Features Temps saw the project use that `next` leaves out. */
export function cutOff(
  next: { mode: DeploymentApiAccess; features: DeploymentApiFeature[] },
  used: readonly DeploymentApiFeature[]
): DeploymentApiFeature[] {
  if (next.mode === 'full') return []
  return used.filter((feature) => !next.features.includes(feature))
}

/** Features the apps may use now that `next` leaves out: the list is replaced. */
export function noLongerAllowed(
  next: { mode: DeploymentApiAccess; features: DeploymentApiFeature[] },
  current: { mode: DeploymentApiAccess; features: DeploymentApiFeature[] }
): DeploymentApiFeature[] {
  return current.mode === 'features' ? cutOff(next, current.features) : []
}

function describe(access: DeploymentApiAccessResponse, slug: string): void {
  newline()
  keyValue('Project', slug)
  keyValue('Access', `${access.mode}${access.chosen ? '' : ' (no choice stored)'}`)
  if (access.features.length > 0) keyValue('Features', access.features.join(', '))
  keyValue('Permissions', access.permissions.length > 0 ? access.permissions.join(', ') : 'no TEMPS_API_TOKEN')
  if (access.used_features.length > 0) keyValue('Seen in use', access.used_features.join(', '))
}

/** Show or change what a project's deployments may do in the Temps API. */
export async function projectDeploymentAccessAction(options: DeploymentAccessOptions): Promise<void> {
  const next = parseAccess(options)
  await requireAuth()
  await setupClient()
  const resolved = await requireProjectSlug(options.project)
  const project = await withSpinner('Fetching project...', async () => {
    const { data, error } =
      resolved.source === 'flag' && /^\d+$/.test(resolved.slug)
        ? await getProject({ client, path: { id: Number(resolved.slug) } })
        : await getProjectBySlug({ client, path: { slug: resolved.slug } })
    if (error || !data) throw new Error(getErrorMessage(error) ?? `Project "${resolved.slug}" not found`)
    return data
  })
  const path = { project_id: project.id }
  const current = await withSpinner('Reading API access...', async () => {
    const { data, error } = await getDeploymentApiAccess({ client, path })
    if (error || !data) throw new Error(getErrorMessage(error) ?? 'Failed to read API access')
    return data
  })

  if (next === null) {
    if (options.json) {
      json({ project: project.slug, ...current })
      return
    }
    describe(current, project.slug)
    if (current.mode === 'full') {
      const suggested = current.used_features.length > 0 ? current.used_features.join(',') : 'flags,email'
      newline()
      warning("This project's apps hold a token with full access.")
      info(
        `Limit it to what they use: ${CLI} projects deployment-access --features ${suggested} --project ${project.slug}`
      )
    }
    const missing = cutOff(current, current.used_features)
    if (current.mode === 'none' && missing.length === 0) {
      newline()
      info(
        `Its apps cannot use the Temps API. Allow what they use: ${CLI} projects deployment-access --features flags,email --project ${project.slug}`
      )
    }
    if (missing.length > 0) {
      newline()
      warning(`The project uses ${missing.join(', ')}, which its apps have no access to.`)
      info(
        `Allow it: ${CLI} projects deployment-access --features ${[...current.features, ...missing].join(',')} --project ${project.slug}`
      )
    }
    return
  }

  const lost = cutOff(next, current.used_features)
  const dropped = noLongerAllowed(next, current).filter((feature) => !lost.includes(feature))
  if (!options.yes && !options.json) {
    if (lost.length > 0) warning(`The project uses ${lost.join(', ')}, which would stop working.`)
    if (dropped.length > 0) {
      warning(`Its apps may use ${dropped.join(', ')} now, and no longer could: the new choice replaces the old one.`)
    }
    if (next.mode !== 'full') {
      const confirmed = await promptConfirm({
        message: 'This applies to running apps at once. Continue?',
        default: lost.length === 0 && dropped.length === 0,
      })
      if (!confirmed) {
        cancelled()
        return
      }
    }
  }
  const updated = await withSpinner('Saving API access...', async () => {
    const { data, error } = await setDeploymentApiAccess({ client, path, body: next })
    if (error || !data) throw new Error(getErrorMessage(error) ?? 'Failed to save API access')
    return data
  })
  if (options.json) {
    json({ project: project.slug, ...updated })
    return
  }
  success(
    `${colors.bold(project.slug)} apps now have ${
      updated.mode === 'features' ? `access to ${updated.features.join(', ')}` : `${updated.mode} access`
    }`
  )
  info('Running apps are already held to it. A change from or to "none" adds or removes TEMPS_API_TOKEN on the next deploy.')
  if (updated.mode !== 'none') {
    info(
      'A token of theirs that is inactive or has expired stays so: activate it, or delete it to have a new one made, in the project settings under Deployment tokens.'
    )
  }
}
