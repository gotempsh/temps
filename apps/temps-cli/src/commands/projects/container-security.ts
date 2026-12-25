// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { requireProjectSlug } from '../../config/resolve-project.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { getContainerSecurity, getProject, getProjectBySlug, updateContainerSecurity, updateReadOnlyRoot, updateRefuseRootImages } from '../../api/sdk.gen.js'
import type { ContainerCapability, ContainerSecurityResponse } from '../../api/types.gen.js'
import { promptConfirm } from '../../ui/prompts.js'
import { withSpinner } from '../../ui/spinner.js'
import { colors, info, json, keyValue, newline, success, warning, cancelled } from '../../ui/output.js'

const CLI = 'bunx @temps-sdk/cli'

interface ContainerSecurityOptions {
  project?: string
  allow?: string[]
  remove?: string[]
  readOnlyRoot?: boolean
  writablePath?: string[]
  refuseRootImages?: boolean
  json?: boolean
  yes?: boolean
}

/**
 * A capability name as Docker and `setcap` spell it: `NET_BIND_SERVICE`,
 * `CAP_NET_BIND_SERVICE` or `cap_net_bind_service`. The server decides what
 * may be allowed; this only normalises the spelling.
 */
export function normalizeCapability(value: string): ContainerCapability {
  const upper = value.trim().toUpperCase()
  const bare = upper.startsWith('CAP_') ? upper.slice(4) : upper
  if (!/^[A-Z_]{1,64}$/.test(bare)) {
    throw new Error(`"${value}" is not a Linux capability name (e.g. NET_BIND_SERVICE)`)
  }
  return bare as ContainerCapability
}

/** The saved value after adding `allow` and removing `remove`, sorted. */
export function nextCapabilities(
  current: readonly ContainerCapability[],
  allow: readonly ContainerCapability[],
  remove: readonly ContainerCapability[]
): ContainerCapability[] {
  const overlap = allow.filter((capability) => remove.includes(capability))
  if (overlap.length > 0) {
    throw new Error(`Cannot both allow and remove ${overlap.join(', ')}`)
  }
  return [...new Set([...current, ...allow])].filter((capability) => !remove.includes(capability)).sort()
}

/**
 * The read-only root filesystem the flags ask for: `undefined` leaves it as
 * it is, `null` is a writable one, and a list names its writable folders.
 */
export function requestedReadOnlyRoot(
  options: Pick<ContainerSecurityOptions, 'readOnlyRoot' | 'writablePath'>
): string[] | null | undefined {
  if (options.readOnlyRoot === false) {
    if (options.writablePath) throw new Error('--writable-path needs a read-only root filesystem; leave out --no-read-only-root')
    return null
  }
  if (options.writablePath) return options.writablePath
  return options.readOnlyRoot ? [] : undefined
}

/** Each setting is saved on its own, so one command changes one of them. */
export function assertOneChange(
  options: Pick<
    ContainerSecurityOptions,
    'allow' | 'remove' | 'readOnlyRoot' | 'writablePath' | 'refuseRootImages'
  >
): void {
  const changes = [
    options.allow ?? options.remove,
    options.readOnlyRoot ?? options.writablePath,
    options.refuseRootImages,
  ].filter((change) => change !== undefined)
  if (changes.length > 1) {
    throw new Error('Change the capabilities, the root filesystem and --refuse-root-images in separate commands')
  }
}

function describe(data: ContainerSecurityResponse, slug: string): void {
  newline()
  keyValue('Project', slug)
  keyValue(
    'Allowed capabilities',
    data.allowed_capabilities.length > 0
      ? data.allowed_capabilities.join(', ')
      : 'none (fully hardened, the default)'
  )
  const writable = data.read_only_root_paths
  keyValue(
    'Root filesystem',
    writable == null
      ? 'writable (the default)'
      : `read-only, except ${[...data.always_writable, ...writable].join(', ')} and volumes`
  )
  keyValue('Images that run as root', data.refuse_root_images ? 'refused' : 'deployed with a warning (the default)')
  newline()
  for (const rule of data.always_enforced) info(`Always: ${rule}`)
  if (!data.can_edit) {
    newline()
    info(data.edit_requirement)
  }
}

/**
 * Show or change what a project's containers may do: which Linux
 * capabilities they get back after Temps drops all of them, whether their
 * root filesystem is read-only, and whether an image that runs as root is
 * refused. Allowing a capability asks for confirmation unless
 * `--yes`; the server still requires an administrator and may ask for MFA.
 */
export async function projectContainerSecurityAction(options: ContainerSecurityOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  const allow = (options.allow ?? []).map(normalizeCapability)
  const remove = (options.remove ?? []).map(normalizeCapability)
  const readOnlyRoot = requestedReadOnlyRoot(options)
  assertOneChange(options)
  const resolved = await requireProjectSlug(options.project)
  const project = await withSpinner('Fetching project...', async () => {
    // `--project` takes a slug or an ID: an all-digit value given there is
    // the ID. A linked, environment or default project is always a slug.
    const { data, error } = resolved.source === 'flag' && /^\d+$/.test(resolved.slug)
      ? await getProject({ client, path: { id: Number(resolved.slug) } })
      : await getProjectBySlug({ client, path: { slug: resolved.slug } })
    if (error || !data) throw new Error(getErrorMessage(error) ?? `Project "${resolved.slug}" not found`)
    return data
  })
  const current = await withSpinner('Reading container security...', async () => {
    const { data, error } = await getContainerSecurity({ client, path: { id: project.id } })
    if (error || !data) throw new Error(getErrorMessage(error) ?? 'Failed to read container security')
    return data
  })

  if (options.refuseRootImages !== undefined) {
    await saveRefuseRootImages(project, options.refuseRootImages, options)
    return
  }
  if (allow.length === 0 && remove.length === 0) {
    if (readOnlyRoot !== undefined) {
      await saveReadOnlyRoot(project, current, readOnlyRoot, options)
      return
    }
    if (options.json) {
      json({ project: project.slug, ...current })
      return
    }
    describe(current, project.slug)
    newline()
    info(`Allow one: ${CLI} projects container-security --allow NET_BIND_SERVICE --project ${project.slug}`)
    info(`Read-only root filesystem: ${CLI} projects container-security --read-only-root --writable-path /run --project ${project.slug}`)
    info(`Refuse images that run as root: ${CLI} projects container-security --refuse-root-images --project ${project.slug}`)
    return
  }

  const next = nextCapabilities(current.allowed_capabilities, allow, remove)
  const added = next.filter((capability) => !current.allowed_capabilities.includes(capability))
  if (added.length > 0 && !options.yes) {
    for (const capability of added) {
      const option = current.options.find((candidate) => candidate.id === capability)
      warning(`Allowing ${capability} for every container of ${project.slug}.`)
      if (option) {
        info(option.description)
        info(`Trade-off: ${option.trade_off}`)
      }
    }
    info('To keep full hardening, remove the file capability from the image (`setcap -r <binary>`) instead.')
    newline()
    const confirmed = await promptConfirm({
      message: `Allow ${added.join(', ')} for ${project.slug}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  const updated = await withSpinner('Saving container security...', async () => {
    const { data, error } = await updateContainerSecurity({
      client,
      path: { id: project.id },
      body: {
        allowed_capabilities: next,
        expected_allowed_capabilities: current.allowed_capabilities,
        acknowledge_risks: added.length > 0,
      },
    })
    if (error || !data) throw new Error(getErrorMessage(error) ?? 'Failed to save container security')
    return data
  })
  if (options.json) {
    json({ project: project.slug, ...updated })
    return
  }
  success(
    updated.allowed_capabilities.length > 0
      ? `${colors.bold(project.slug)} containers may use ${updated.allowed_capabilities.join(', ')}`
      : `${colors.bold(project.slug)} containers are fully hardened`
  )
  info(`Applies from the next deployment: ${CLI} deploy --project ${project.slug}`)
}

async function saveReadOnlyRoot(
  project: { id: number; slug: string },
  current: ContainerSecurityResponse,
  paths: string[] | null,
  options: ContainerSecurityOptions
): Promise<void> {
  const updated = await withSpinner('Saving container security...', async () => {
    const { data, error } = await updateReadOnlyRoot({
      client,
      path: { id: project.id },
      body: { writable_paths: paths, expected_writable_paths: current.read_only_root_paths ?? null },
    })
    if (error || !data) throw new Error(getErrorMessage(error) ?? 'Failed to save container security')
    return data
  })
  if (options.json) {
    json({ project: project.slug, ...updated })
    return
  }
  const writable = updated.read_only_root_paths
  success(
    writable == null
      ? `${colors.bold(project.slug)} containers can write to their root filesystem`
      : `${colors.bold(project.slug)} containers get a read-only root filesystem; writable: ${[...updated.always_writable, ...writable].join(', ')} and volumes`
  )
  info(`Applies from the next deployment: ${CLI} deploy --project ${project.slug}`)
}

async function saveRefuseRootImages(
  project: { id: number; slug: string },
  refuse: boolean,
  options: ContainerSecurityOptions
): Promise<void> {
  const updated = await withSpinner('Saving container security...', async () => {
    const { data, error } = await updateRefuseRootImages({
      client,
      path: { id: project.id },
      body: { refuse_root_images: refuse },
    })
    if (error || !data) throw new Error(getErrorMessage(error) ?? 'Failed to save container security')
    return data
  })
  if (options.json) {
    json({ project: project.slug, ...updated })
    return
  }
  success(
    updated.refuse_root_images
      ? `${colors.bold(project.slug)} refuses images that run as root`
      : `${colors.bold(project.slug)} deploys images that run as root, with a warning`
  )
  info(`Applies from the next deployment: ${CLI} deploy --project ${project.slug}`)
}
