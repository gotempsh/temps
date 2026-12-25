// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// `temps environments image-source ...`: the image an environment follows in
// a registry. Temps reads the registry on an interval and deploys the image
// when it changes.
import type { Command } from 'commander'
import { client } from '../../lib/api-client.js'
import {
  deleteImageSource,
  getImageSource,
  putImageSource,
  syncImageSource,
} from '../../api/sdk.gen.js'
import type {
  ImageSourceDeploymentResponse,
  ImageSourceResponse,
  ImageSourceStatusResponse,
  PolicyKind,
  PutImageSourceRequest,
} from '../../api/types.gen.js'
import { call, confirmRisk, fail, parseIntegerFlag } from '../../lib/command-kit.js'
import { withSpinner } from '../../ui/spinner.js'
import { ValidationError } from '../../utils/errors.js'
import { formatRelativeTime, info, json, keyValue, newline, success, warning } from '../../ui/output.js'
import { connect, resolveTarget, type Target } from './workload.js'

const POLICIES: PolicyKind[] = ['tag', 'semver', 'alphabetical', 'numerical']

interface TargetOptions {
  project?: string
  json?: boolean
}

export interface SetOptions extends TargetOptions {
  image?: string
  policy?: string
  tag?: string
  semverRange?: string
  tagPattern?: string
  interval?: string
  paused?: boolean
}

interface SyncOptions extends TargetOptions {
  redeploy?: boolean
}

interface RemoveOptions extends TargetOptions {
  yes?: boolean
}

const SET_EXAMPLES = `
Examples:
  Follow one tag and redeploy when it moves:
    $ temps environments image-source set production -p web --image ghcr.io/org/app --tag latest
  Deploy the highest 1.x release:
    $ temps environments image-source set production -p web --image ghcr.io/org/app --semver-range ">=1.0.0, <2.0.0"
  Deploy the highest build number among tags like main-3f2a-42:
    $ temps environments image-source set production -p web --image ghcr.io/org/app \\
        --policy numerical --tag-pattern "main-[0-9a-f]+-(\\d+)"
`

export function registerEnvironmentImageSourceCommands(environments: Command): void {
  const imageSource = environments
    .command('image-source')
    .description('The image an environment follows in a registry and redeploys when it changes')

  imageSource
    .command('show <environment>')
    .description('Show what the environment follows and how its last scan went')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(showCmd)

  imageSource
    .command('set <environment>')
    .description('Follow an image, or replace what the environment follows')
    .option('-p, --project <project>', 'Project slug or ID')
    .requiredOption('--image <image>', 'Repository to follow, without a tag or digest (e.g. ghcr.io/org/app)')
    .option('--policy <policy>', `Which tag to deploy: ${POLICIES.join(', ')} (default: tag with --tag, semver with --semver-range)`)
    .option('--tag <tag>', 'The tag to follow (policy tag)')
    .option('--semver-range <range>', 'Version requirement, e.g. ">=1.0.0, <2.0.0" (policy semver)')
    .option('--tag-pattern <regex>', 'Only tags matching this expression count; its first group is what is compared (not with policy tag)')
    .option('--interval <seconds>', 'Seconds between scans, 60 to 86400 (default 300)')
    .option('--paused', 'Save the configuration without scanning; left out, a paused source stays paused until it is resumed')
    .option('--json', 'Output in JSON format')
    .addHelpText('after', SET_EXAMPLES)
    .action(setCmd)

  imageSource
    .command('sync <environment>')
    .description('Scan the registry now instead of waiting for the next interval')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--redeploy', 'Deploy what the registry serves even if it was deployed before (after a failed deployment or a rollback); nothing is deployed if the environment already runs it and no other deployment is on its way')
    .option('--json', 'Output in JSON format')
    .action(syncCmd)

  imageSource
    .command('pause <environment>')
    .description('Keep the configuration and stop scanning')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action((environment: string, options: TargetOptions) => pauseCmd(environment, options, true))

  imageSource
    .command('resume <environment>')
    .description('Scan again after a pause')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action((environment: string, options: TargetOptions) => pauseCmd(environment, options, false))

  imageSource
    .command('remove <environment>')
    .description('Stop following the image; the environment keeps its current deployment')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-y, --yes', 'Skip confirmation')
    .option('--json', 'Output in JSON format')
    .action(removeCmd)
}

/**
 * The request for `set`'s flags, or a `ValidationError` naming the flag that
 * is missing or does not belong to the policy. Runs before any request.
 */
export function buildImageSourceRequest(options: SetOptions): PutImageSourceRequest {
  const text = (value: string | undefined) => (value === undefined || value.trim() === '' ? undefined : value.trim())
  const image = text(options.image)
  if (!image) throw new ValidationError('--image is required, e.g. --image ghcr.io/org/app')
  // A tag follows the last `/`, a digest follows `@`; the colon of a registry
  // port comes before a `/`.
  if (/@|:[^/]*$/.test(image)) {
    throw new ValidationError(`--image takes the repository without a tag or digest, got "${image}"; name the tag with --tag`)
  }
  const tag = text(options.tag)
  const semverRange = text(options.semverRange)
  const tagPattern = text(options.tagPattern)

  let policy: PolicyKind
  if (options.policy !== undefined) {
    if (!POLICIES.includes(options.policy as PolicyKind)) {
      throw new ValidationError(`Unknown --policy "${options.policy}"; use one of: ${POLICIES.join(', ')}`)
    }
    policy = options.policy as PolicyKind
  } else if (tag && !semverRange) {
    policy = 'tag'
  } else if (semverRange && !tag) {
    policy = 'semver'
  } else {
    throw new ValidationError('Say which tag to deploy: --tag <tag>, --semver-range <range>, or --policy numerical|alphabetical')
  }

  if (policy === 'tag') {
    if (!tag) throw new ValidationError('--policy tag needs --tag <tag>')
    if (semverRange) throw new ValidationError('--semver-range does not apply to --policy tag')
    if (tagPattern) throw new ValidationError('--tag-pattern does not apply to --policy tag, which follows exactly one tag')
  } else {
    if (tag) throw new ValidationError(`--tag does not apply to --policy ${policy}; use --tag-pattern to narrow the tags it considers`)
    if (policy === 'semver' && !semverRange) throw new ValidationError('--policy semver needs --semver-range <range> ("*" for any version)')
    if (policy !== 'semver' && semverRange) throw new ValidationError(`--semver-range does not apply to --policy ${policy}`)
  }

  return {
    image,
    policy,
    tag: policy === 'tag' ? tag : null,
    semver_range: policy === 'semver' ? semverRange : null,
    tag_pattern: policy === 'tag' ? null : (tagPattern ?? null),
    interval_seconds:
      options.interval === undefined ? undefined : parseIntegerFlag(options.interval, '--interval', 60, 86400),
    // Left out, a source that is paused stays paused: changing what is
    // followed must not resume one that a rollback paused.
    ...(options.paused ? { paused: true } : {}),
  }
}

/**
 * A saved source's configuration with only `paused` changed, for the version
 * that was read: if the source is another one by the time this arrives, the
 * server refuses it instead of putting the configuration read here back.
 */
export function withPaused(source: ImageSourceResponse, paused: boolean): PutImageSourceRequest {
  return {
    version: source.version,
    image: source.image,
    policy: source.policy,
    tag: source.tag ?? null,
    semver_range: source.semver_range ?? null,
    tag_pattern: source.tag_pattern ?? null,
    interval_seconds: source.interval_seconds,
    paused,
  }
}

/** When the next scan happens, for a time that is usually in the future. */
export function describeNextScan(nextScanAt: string, now: number = Date.now()): string {
  const seconds = Math.round((new Date(nextScanAt).getTime() - now) / 1000)
  if (seconds <= 0) return 'due now'
  if (seconds < 90) return `in ${seconds}s`
  const minutes = Math.round(seconds / 60)
  if (minutes < 90) return `in ${minutes}m`
  return `in ${Math.round(minutes / 60)}h`
}

function describePolicy(source: ImageSourceResponse): string {
  const pattern = source.tag_pattern ? `, tags matching ${source.tag_pattern}` : ''
  switch (source.policy) {
    case 'tag':
      return `tag ${source.tag}`
    case 'semver':
      return `highest version in ${source.semver_range}${pattern}`
    case 'numerical':
      return `highest number${pattern}`
    case 'alphabetical':
      return `last in alphabetical order${pattern}`
  }
}

/** How a paused source came to be paused, and what resuming it does. */
export function describePause(source: ImageSourceResponse): string {
  return source.pause_reason === 'rollback'
    ? 'paused after a rollback; resume it to deploy the next new image (the rollback stays)'
    : 'paused'
}

function describeDeployment(deployment: ImageSourceDeploymentResponse): string {
  return [`#${deployment.deployment_id}`, deployment.tag, deployment.digest].filter(Boolean).join(' ')
}

/**
 * The last image a deployment was asked for, and how that went once there is
 * one: the newest deployment can still be of an earlier image.
 */
export function describeRequested(source: ImageSourceResponse): string {
  if (!source.last_attempted_digest) return 'nothing yet'
  const when = source.last_attempted_at ? ` (${formatRelativeTime(source.last_attempted_at)})` : ''
  const deployment = source.last_deployment
  const outcome =
    deployment && deployment.digest === source.last_attempted_digest
      ? `, #${deployment.deployment_id} ${deployment.state}`
      : ''
  return `${source.last_attempted_tag ?? ''} ${source.last_attempted_digest}`.trim() + when + outcome
}

export function describeScan(source: ImageSourceResponse): string {
  const when = source.last_scan_at ? ` (${formatRelativeTime(source.last_scan_at)})` : ''
  switch (source.last_scan_status) {
    case 'ok':
      return `found ${source.last_seen_tag ?? '?'} ${source.last_seen_digest ?? ''}`.trimEnd() + when
    case 'no_match':
      return `no tag matches the policy${when}`
    case 'held':
      return `found ${source.last_seen_tag ?? '?'}, not deployed yet: ${source.last_scan_error ?? 'it is looked at again soon'}${when}`
    case 'failed':
      return `failed: ${source.last_scan_error ?? 'unknown error'}${when}` +
        (source.consecutive_failures > 1 ? `, ${source.consecutive_failures} in a row` : '')
    default:
      return 'not scanned yet'
  }
}

function printSource(name: string, source: ImageSourceResponse): void {
  newline()
  keyValue('Environment', name)
  keyValue('Image', source.image)
  keyValue('Deploys', describePolicy(source))
  keyValue('Scans', source.paused ? describePause(source) : `every ${source.interval_seconds}s, next ${describeNextScan(source.next_scan_at)}`)
  keyValue('Last scan', describeScan(source))
  keyValue('Deploy requested', describeRequested(source))
  if (source.last_deployed) keyValue('Last went live', describeDeployment(source.last_deployed))
  if (source.last_failed) keyValue('Last failed', describeDeployment(source.last_failed))
  newline()
}

/**
 * The environment a command names. Every request these commands make carries
 * the project and the environment together, and the server answers 404 for
 * an environment of another project, so a numeric ID can stand without the
 * project's list of environments, which a key limited to one environment is
 * refused.
 */
function resolveImageSourceTarget(project: string | undefined, environment: string): Promise<Target> {
  return resolveTarget(project, environment, { idWhenListRefused: true })
}

/** The `version` of an environment that follows nothing: a first save names it. */
const NO_SOURCE_VERSION = 'none'

interface SourcePath {
  project_id: number
  environment_id: number
}

async function fetchStatus(path: SourcePath): Promise<ImageSourceStatusResponse> {
  return call('Could not read the image source', () => getImageSource({ client, path }), 'Fetching image source...')
}

/** Whether a write was refused because the source is not the version it named any more. */
function sourceChanged(response: Response | undefined, error: unknown): boolean {
  return (
    response?.status === 409 &&
    typeof error === 'object' &&
    error !== null &&
    (error as { title?: unknown }).title === 'Image Source Changed'
  )
}

/**
 * Send a write that names the version of the source this command read. When
 * the server refuses it because the source changed meanwhile, read it again
 * and say what it is now: nothing was written, and whether to repeat the
 * command depends on what somebody else just did.
 */
async function write<T>(
  what: string,
  spinner: string,
  name: string,
  path: SourcePath,
  request: () => Promise<{ data?: T; error?: unknown; response?: Response }>,
): Promise<T> {
  const { data, error, response } = await withSpinner(spinner, request)
  if (sourceChanged(response, error)) {
    const now = (await fetchStatus(path)).source
    const state = now
      ? `${name} now follows ${now.image} (${describePolicy(now)}${now.paused ? ', paused' : ''})`
      : `${name} no longer follows an image`
    throw new Error(
      `${what}: the image source was changed or removed while this command ran, so nothing was written. ${state}. Run the command again if it still applies.`,
    )
  }
  if (response ? !response.ok : error !== undefined && error !== null) fail(what, error)
  return data as T
}

async function showCmd(environment: string, options: TargetOptions): Promise<void> {
  await connect()
  const target = await resolveImageSourceTarget(options.project, environment)
  const status = await fetchStatus({ project_id: target.projectId, environment_id: target.environmentId })
  if (options.json) {
    json(status)
    return
  }
  const name = `${target.projectSlug}/${target.environmentSlug}`
  if (!status.available && status.unavailable_reason) warning(status.unavailable_reason)
  if (!status.source) {
    info(`${name} follows no image. Follow one with: temps environments image-source set ${target.environmentSlug} -p ${target.projectSlug} --image <image> --tag <tag>`)
    return
  }
  printSource(name, status.source)
}

async function setCmd(environment: string, options: SetOptions): Promise<void> {
  const body = buildImageSourceRequest(options)
  await connect()
  const target = await resolveImageSourceTarget(options.project, environment)
  const path = { project_id: target.projectId, environment_id: target.environmentId }
  const name = `${target.projectSlug}/${target.environmentSlug}`
  // Replaces the source that is there now, and only that one; when there is
  // none, creates one only while there is still none.
  const current = (await fetchStatus(path)).source
  const saved = await write('Could not save the image source', 'Saving image source...', name, path, () =>
    putImageSource({ client, path, body: { ...body, version: current ? current.version : NO_SOURCE_VERSION } }),
  )
  if (options.json) {
    json(saved)
    return
  }
  success(saved.paused ? `${name} is set to follow ${saved.image} (paused)` : `${name} follows ${saved.image}; the next scan deploys what it finds`)
  printSource(name, saved)
}

async function syncCmd(environment: string, options: SyncOptions): Promise<void> {
  await connect()
  const target = await resolveImageSourceTarget(options.project, environment)
  const redeploy = options.redeploy ?? false
  const path = { project_id: target.projectId, environment_id: target.environmentId }
  const name = `${target.projectSlug}/${target.environmentSlug}`
  const current = (await fetchStatus(path)).source
  if (!current) throw new Error(`${name} follows no image, so there is nothing to scan`)
  const synced = await write('Could not request a scan', 'Requesting a scan...', name, path, () =>
    syncImageSource({ client, path, body: { version: current.version, redeploy } }),
  )
  if (options.json) {
    json(synced)
    return
  }
  success(
    redeploy
      ? `Scan requested for ${name} (${synced.image}); it deploys what the registry serves unless the environment already runs it and no other deployment is on its way`
      : `Scan requested for ${name} (${synced.image}); a new image is deployed when found`,
  )
}

async function pauseCmd(environment: string, options: TargetOptions, paused: boolean): Promise<void> {
  await connect()
  const target = await resolveImageSourceTarget(options.project, environment)
  const path = { project_id: target.projectId, environment_id: target.environmentId }
  const name = `${target.projectSlug}/${target.environmentSlug}`
  const status = await fetchStatus(path)
  if (!status.source) throw new Error(`${name} follows no image, so there is nothing to ${paused ? 'pause' : 'resume'}`)
  const current = status.source
  const saved = await write(
    paused ? 'Could not pause the image source' : 'Could not resume the image source',
    paused ? 'Pausing...' : 'Resuming...',
    name,
    path,
    () => putImageSource({ client, path, body: withPaused(current, paused) }),
  )
  if (options.json) {
    json(saved)
    return
  }
  success(paused ? `${name} no longer scans ${saved.image}` : `${name} scans ${saved.image} again`)
}

async function removeCmd(environment: string, options: RemoveOptions): Promise<void> {
  await connect()
  const target = await resolveImageSourceTarget(options.project, environment)
  const path = { project_id: target.projectId, environment_id: target.environmentId }
  const name = `${target.projectSlug}/${target.environmentSlug}`
  const status = await fetchStatus(path)
  if (!status.source) throw new Error(`${name} follows no image, so there is nothing to remove`)
  const confirmed = await confirmRisk(
    [`${name} will stop following ${status.source.image}. It keeps its current deployment and is no longer redeployed when the registry changes.`],
    'Stop following this image?',
    options.yes,
    options.json,
  )
  if (!confirmed) return
  // The source that was named in the question, and no other.
  const current = status.source
  await write('Could not remove the image source', 'Removing image source...', name, path, () =>
    deleteImageSource({ client, path, query: { version: current.version } }),
  )
  if (options.json) {
    json({ removed: true, image: current.image })
    return
  }
  success(`${name} no longer follows ${current.image}`)
}
