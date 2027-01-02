// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { randomUUID } from 'node:crypto'
import { existsSync, statSync } from 'node:fs'
import { lstat, open, readFile, readdir, stat } from 'node:fs/promises'
import { basename, join, resolve } from 'node:path'
import {
  createProject,
  deleteProject,
  deployFromUploadedSource,
  getEnvironments,
  getSourceDeploymentByUploadRequestId,
  getProject,
  getProjectBySlug,
  inspectDropArchive,
  updateProjectSettings,
} from '../../api/sdk.gen.js'
import type { EnvironmentResponse, ProjectResponse, SourceType } from '../../api/types.gen.js'
import { requireAuth, config, credentials } from '../../config/store.js'
import { client, getErrorMessage, normalizeApiUrl, setupClient } from '../../lib/api-client.js'
import { markDeploymentResult, watchDeployment } from '../../lib/deployment-watcher.jsx'
import { failSpinner, startSpinner, succeedSpinner } from '../../ui/spinner.js'
import { info, success, warning } from '../../ui/output.js'
import { openFile } from '../../lib/files.js'
import { fileForm, isUnreadable } from '../../lib/multipart.js'
import { makeTemporaryDirectory } from '../../lib/temporary-directory.js'
import { writeZipFile, type ZipFileEntry } from '../../lib/zip.js'
import { InspectionArchive } from './drop-inspection.js'
import { isIgnored, parseIgnoreFile, type IgnoreRule } from '../../lib/ignore-rules.js'
import { refusal, scopeRefused } from './target.js'

interface DropOptions {
  name?: string
  preset?: string
  directory?: string
  project?: string
  environment?: string
  wait?: boolean
  timeout?: string
}

interface Candidate {
  directory: string
  preset: string
  label: string
  confidence: string
  reason: string
  isStatic: boolean
  composePath?: string | null
}

interface Inspection {
  suggestedName: string
  candidates: Candidate[]
}

export function slugName(value: string): string {
  const slug = value
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 63)
  return slug || `drop-${Math.random().toString(36).slice(2, 10)}`
}

/**
 * Names never uploaded, whatever an ignore file says: version control,
 * dependency trees, environment files, keys and OS litter. An ignore file's
 * `!` rule cannot re-include them.
 */
const ALWAYS_LEFT_OUT_DIRECTORIES = new Set(['.git', 'node_modules'])
function isAlwaysLeftOutFile(name: string): boolean {
  const lower = name.toLowerCase()
  return (
    lower === '.env' ||
    lower.startsWith('.env.') ||
    lower.endsWith('.pem') ||
    lower.endsWith('.key') ||
    lower === 'credentials.json' ||
    lower === '.ds_store'
  )
}

/** Ignore files read in every directory, in this order (later rules win). */
export const DROP_IGNORE_FILES = ['.gitignore', '.tempsignore']

/**
 * Every file under `root` that `drop` uploads, relative to it, plus what it
 * leaves out. Honours `.gitignore` and `.tempsignore` (same syntax, read in
 * every directory) on top of the names that are never uploaded. `skipped`
 * lists each left-out entry once, without descending into it. A symbolic
 * link that would be uploaded is an error, as before; an ignored one is
 * simply left out.
 */
export async function collectDropFiles(
  root: string
): Promise<{ files: string[]; skipped: string[] }> {
  const files: string[] = []
  const skipped: string[] = []
  const walk = async (relative: string, inherited: IgnoreRule[]): Promise<void> => {
    const directory = relative ? join(root, relative) : root
    let rules = inherited
    for (const ignoreFile of DROP_IGNORE_FILES) {
      const ignorePath = join(directory, ignoreFile)
      const metadata = await lstat(ignorePath).catch(() => null)
      if (metadata?.isFile()) {
        rules = rules.concat(parseIgnoreFile(await readFile(ignorePath, 'utf8'), relative))
      }
    }
    const entries = await readdir(directory, { withFileTypes: true })
    entries.sort((a, b) => a.name.localeCompare(b.name))
    for (const entry of entries) {
      const path = relative ? `${relative}/${entry.name}` : entry.name
      const metadata = await lstat(join(root, path))
      const isDirectory = metadata.isDirectory()
      if (
        (isDirectory && ALWAYS_LEFT_OUT_DIRECTORIES.has(entry.name)) ||
        (!isDirectory && isAlwaysLeftOutFile(entry.name)) ||
        isIgnored(rules, path, isDirectory)
      ) {
        skipped.push(isDirectory ? `${path}/` : path)
      } else if (metadata.isSymbolicLink()) {
        throw new Error(`Drop does not follow symbolic links: ${join(root, path)}`)
      } else if (isDirectory) {
        await walk(path, rules)
      } else if (!metadata.isFile()) {
        // FIFOs, sockets and devices: reading one can block forever.
        skipped.push(path)
      } else if (/[\r\n]/.test(path)) {
        // Kept out of archives: such a name is almost always a mistake and
        // some extractors and tools split on line breaks.
        throw new Error(`Drop cannot package a file whose name contains a line break: ${JSON.stringify(path)}`)
      } else {
        files.push(path)
      }
    }
  }
  await walk('', [])
  return { files, skipped }
}

/** What the server accepts in every endpoint an archive is sent to. */
export const MAX_ARCHIVE_BYTES = 500 * 1024 * 1024

/** Refuse what the server would refuse, before sending it. `bytes` is `Infinity` when only that it is over is known. */
export function assertArchiveSize(bytes: number, isDirectory: boolean): void {
  if (bytes <= MAX_ARCHIVE_BYTES) return
  const limit = `${MAX_ARCHIVE_BYTES / 1024 / 1024} MiB`
  throw new Error(
    (Number.isFinite(bytes)
      ? // Two decimals, rounded up: just over the limit must not read as the limit.
        `The archive is ${(Math.ceil((bytes / 1024 / 1024) * 100) / 100).toFixed(2)} MiB and Temps accepts at most ${limit}`
      : `The archive is larger than the ${limit} Temps accepts`) +
      '. Nothing was uploaded. ' +
      (isDirectory
        ? 'Leave large files out with a .tempsignore file (same syntax as .gitignore)'
        : 'Make it again without its large files')
  )
}

/** An archive on disk, read while it is sent: it is never held in memory, unless it comes from a pipe. */
export async function openArchive(path: string, limit = MAX_ARCHIVE_BYTES): Promise<{ archive: Blob; size: number }> {
  const file = await stat(path)
  // Say now why it cannot be read. A pipe can be opened only once, below.
  if (file.isFile()) await (await open(path)).close()
  const archive = await openFile(path, limit)
  if (!archive) throw new Error(`Could not read the archive ${path}: it is no longer there`)
  // Node gives the size of a file's Blob modulo 4 GiB.
  if (file.isFile()) return { archive, size: file.size }
  // Of a pipe, nothing is read past the limit.
  return { archive, size: archive.size > limit ? Infinity : archive.size }
}

function archiveForm(archive: Blob, filename = 'source.zip'): FormData | Blob {
  return fileForm(archive, filename, 'application/zip')
}

/**
 * Package `directory` into an archive file. `inspection` is what the server
 * needs of it to detect the preset (see `InspectionArchive`).
 */
export async function zipDirectory(
  directory: string
): Promise<{ archive: Blob; size: number; inspection: Blob; skipped: string[]; cleanup: () => void }> {
  const { files, skipped } = await collectDropFiles(directory)
  if (files.length === 0) {
    throw new Error(`Nothing to upload in ${directory}: every file is ignored or never uploaded`)
  }
  // Stream each file through deflate into an archive file, and send that file:
  // neither the raw tree nor the archive is held in memory.
  const temporary = await makeTemporaryDirectory('temps-drop-')
  try {
    const inspection = new InspectionArchive()
    const entries: ZipFileEntry[] = []
    for (const file of files) {
      const metadata = await stat(join(directory, file))
      const entry = { name: file, mode: metadata.mode, modified: metadata.mtime }
      entries.push({ ...entry, path: join(directory, file), onChunk: inspection.add(entry) })
    }
    const archivePath = join(temporary.path, 'source.zip')
    await writeZipFile(archivePath, entries)
    const { archive, size } = await openArchive(archivePath)
    return { archive, size, inspection: inspection.build() ?? archive, skipped, cleanup: temporary.remove }
  } catch (error) {
    temporary.remove()
    throw error
  }
}

/** One line per left-out entry, capped so a huge ignored tree does not flood the terminal. */
export function describeSkipped(skipped: string[], limit = 20): string {
  const shown = skipped.slice(0, limit).map((path) => `  ${path}`)
  if (skipped.length > limit) shown.push(`  ... and ${skipped.length - limit} more`)
  return `Left out of the upload (.gitignore, .tempsignore, or never uploaded):\n${shown.join('\n')}`
}

/**
 * Source types that can receive an uploaded archive. Everything else has a
 * dedicated command, and silently deploying into it would be a surprise.
 */
const UPLOADABLE_SOURCE_TYPES: SourceType[] = ['uploaded_source', 'static_files']

const COMMAND_BY_SOURCE_TYPE: Partial<Record<SourceType, string>> = {
  git: 'deploy',
  docker_image: 'deploy:image',
  manual: 'deploy:image',
}

/**
 * A build directory in one spelling, to compare what a project stores with what
 * the server detects: relative to the source root, which is `.`. Projects can
 * still have `/`, `./` or `apps/web/` stored, which are the same directories.
 */
export function normalizeDirectory(directory?: string | null): string {
  const path = (directory ?? '').trim().replace(/\\/g, '/')
  return path.replace(/^(?:\.?\/)+/, '').replace(/\/+$/, '') || '.'
}

/** What to pass instead of a project name the API key may not look up. */
const PASS_PROJECT_ID =
  "Pass the project's numeric ID with --project instead: an API key limited to one project may not look projects up by name."

/**
 * Look up an existing project by slug or numeric ID.
 *
 * Only ever called with an explicit `--project` value. It deliberately does
 * NOT go through `resolveProjectSlug()`, which would also consult
 * `.temps/config.json`, `TEMPS_PROJECT` and the context default — picking
 * those up would change what a bare `drop ./` does for anyone who has linked
 * the directory, turning a create into an overwrite without being asked.
 */
async function resolveExistingProject(reference: string): Promise<ProjectResponse> {
  const numericId = /^\d+$/.test(reference) ? Number.parseInt(reference, 10) : null
  const result = numericId === null
    ? await getProjectBySlug({ client, path: { slug: reference } })
    : await getProject({ client, path: { id: numericId } })
  if (result.error || !result.data) {
    const status = result.response?.status
    if (status === 403) {
      const byName = numericId === null && scopeRefused(result.error)
      throw new Error(
        `Could not look up project "${reference}": ${refusal(result.error)}` +
          (byName ? `\n${PASS_PROJECT_ID}` : '')
      )
    }
    if (status === undefined || status === 404) {
      throw new Error(
        `Project "${reference}" not found. It does not exist, or you are not a member of it`
      )
    }
    throw new Error(`Could not look up project "${reference}": ${getErrorMessage(result.error)}`)
  }
  return result.data as ProjectResponse
}

/**
 * Reject targets whose deployments come from somewhere other than an upload.
 *
 * A project that has opted into alternate sources is accepted whatever its
 * `source_type` is — that opt-in exists precisely so a Git project can also be
 * shipped from a local folder while keeping its repository. Mirrors the
 * server's check in `deploy_from_uploaded_source`; failing here first just
 * turns a round trip and a 400 into an immediate, more specific message.
 */
export function assertUploadable(
  project: Pick<ProjectResponse, 'slug' | 'source_type' | 'allow_alternate_sources'>,
): void {
  if (UPLOADABLE_SOURCE_TYPES.includes(project.source_type)) return
  if (project.allow_alternate_sources) return
  const command = COMMAND_BY_SOURCE_TYPE[project.source_type]
  const alternative = command
    ? `\nDeploy it from its configured source: bunx @temps-sdk/cli ${command} --project ${project.slug}`
    : ''
  throw new Error(
    `Project "${project.slug}" deploys from ${project.source_type}, ` +
    `so it cannot take an uploaded source archive.\n` +
    `Allow it to: bunx @temps-sdk/cli projects source --project ${project.slug} --allow-alternate` +
    alternative
  )
}

/**
 * Choose which detected project inside the archive to deploy.
 *
 * `--preset`/`--directory` filter. Among what they leave, an existing project
 * keeps what it is configured to build: the candidate with its directory and
 * its preset (one directory can offer several), then one with its directory.
 * So a re-drop of the same folder stays on the same build instead of jumping
 * to whichever candidate the server happened to rank first.
 */
export function selectCandidate(
  candidates: Candidate[],
  options: Pick<DropOptions, 'preset' | 'directory'>,
  current?: Pick<ProjectResponse, 'directory' | 'preset'>,
): Candidate | undefined {
  const matches = candidates.filter((item) =>
    (!options.preset || item.preset === options.preset) &&
    (!options.directory || item.directory === options.directory)
  )
  if (!current) return matches[0]
  const directory = normalizeDirectory(current.directory)
  const sameDirectory = matches.filter((item) => normalizeDirectory(item.directory) === directory)
  return sameDirectory.find((item) => item.preset === current.preset) ?? sameDirectory[0] ?? matches[0]
}

/**
 * Persist `directory`/`preset` when the archive no longer matches what the
 * project is configured to build — and nothing else. Ports, resource limits,
 * environment variables and domains are left alone: re-uploading source is not
 * an invitation to re-provision the service. Same contract as the console.
 */
async function syncBuildConfig(project: ProjectResponse, candidate: Candidate): Promise<void> {
  const nextDirectory = normalizeDirectory(candidate.directory)
  const changes = buildConfigChanges(project, candidate)
  if (changes.length === 0) return

  startSpinner('Updating build configuration...')
  const updated = await updateProjectSettings({
    client,
    path: { project_id: project.id },
    body: {
      directory: nextDirectory,
      preset: candidate.preset,
      ...(candidate.preset === 'docker-compose' && candidate.composePath
        ? { preset_config: { composePath: candidate.composePath } }
        : {}),
    },
  })
  if (updated.error && updated.response?.status === 403 && scopeRefused(updated.error)) {
    // A key limited to the project deploys it as it is configured.
    throw new Error(
      `The archive does not match how project "${project.slug}" builds (${changes.join(', ')}), ` +
        `and this API key may not change that: ${refusal(updated.error)}\n` +
        `Choose what the project builds with --preset and --directory, or change its build ` +
        `settings once with a login or key that is not limited to the project.`
    )
  }
  if (updated.error) throw new Error(JSON.stringify(updated.error))
  succeedSpinner(`Build config updated: ${changes.join(', ')}`)

  // Build config is shared with the project's primary source, so on a project
  // that normally builds from somewhere else (a Git repo, typically) this drop
  // has just changed how the NEXT ordinary deploy builds too. Say so — finding
  // that out from a surprising build later is exactly the kind of silent
  // change the alternate-sources opt-in is meant to keep deliberate.
  if (!UPLOADABLE_SOURCE_TYPES.includes(project.source_type)) {
    warning(
      `These build settings also apply to ${project.slug}'s ${project.source_type} deployments. ` +
      `Re-run \`projects settings\` if the next non-drop deploy should build differently.`
    )
  }
}

/** Human-readable list of what re-detection would change about the project. */
export function buildConfigChanges(
  project: Pick<ProjectResponse, 'directory' | 'preset'>,
  candidate: Pick<Candidate, 'directory' | 'preset'>,
): string[] {
  const changes: string[] = []
  const nextDirectory = normalizeDirectory(candidate.directory)
  const currentDirectory = normalizeDirectory(project.directory)
  if (nextDirectory !== currentDirectory) {
    changes.push(`directory ${currentDirectory} → ${nextDirectory}`)
  }
  if (candidate.preset !== project.preset) {
    changes.push(`preset ${project.preset || 'none'} → ${candidate.preset}`)
  }
  return changes
}

/** Pick the target environment for an existing project, honouring `--environment`. */
export function selectEnvironment(
  environments: EnvironmentResponse[],
  wanted: string | undefined,
  projectSlug: string,
): EnvironmentResponse {
  if (wanted) {
    const named = environments.find((item) => item.name === wanted)
    if (named) return named
    const available = environments.map((item) => item.name).join(', ') || 'none'
    throw new Error(
      `Project "${projectSlug}" has no environment named "${wanted}" (available: ${available})`
    )
  }
  const fallback = environments.find((item) => item.name === 'production') || environments[0]
  if (!fallback) throw new Error(`Project "${projectSlug}" has no environments`)
  return fallback
}

export async function drop(path: string, options: DropOptions): Promise<void> {
  await requireAuth()
  await setupClient()
  if (options.environment && !options.project) {
    throw new Error('--environment requires --project: a newly created project only has production')
  }
  const sourcePath = resolve(path)
  if (!existsSync(sourcePath)) throw new Error(`Path does not exist: ${sourcePath}`)

  const isDirectory = statSync(sourcePath).isDirectory()
  if (!isDirectory && !sourcePath.toLowerCase().endsWith('.zip')) {
    throw new Error('Source drop accepts a directory or .zip archive')
  }

  startSpinner('Preparing source archive...')
  let cleanup = () => {}
  let archive: Blob
  let size: number
  let inspectionArchive: Blob
  let skipped: string[] = []
  if (isDirectory) {
    const prepared = await zipDirectory(sourcePath)
    archive = prepared.archive
    size = prepared.size
    inspectionArchive = prepared.inspection
    cleanup = prepared.cleanup
    skipped = prepared.skipped
  } else {
    ;({ archive, size } = await openArchive(sourcePath))
    inspectionArchive = archive
  }

  const apiUrl = normalizeApiUrl(config.get('apiUrl'))
  const apiKey = await credentials.getApiKey()
  const headers = { Authorization: `Bearer ${apiKey}` }

  let projectId: number | undefined
  try {
    assertArchiveSize(size, isDirectory)
    succeedSpinner(`Prepared ${(size / 1024 / 1024).toFixed(2)} MiB ZIP`)
    if (skipped.length > 0) info(describeSkipped(skipped))
    startSpinner('Detecting project preset...')
    const inspected = await inspectDropArchive({
      client,
      body: { file: inspectionArchive },
      bodySerializer: () =>
        archiveForm(inspectionArchive, isDirectory ? `${basename(sourcePath)}.zip` : basename(sourcePath)),
    })
    if (inspected.error || !inspected.data) {
      throw new Error(JSON.stringify(inspected.error || 'Preset inspection returned no data'), {
        cause: inspected.error,
      })
    }
    const inspection = inspected.data as Inspection

    // `--project` targets a project that already exists; without it the
    // command creates one, exactly as it always has.
    const existing = options.project ? await resolveExistingProject(options.project) : null
    if (existing) assertUploadable(existing)

    const candidate = selectCandidate(inspection.candidates, options, existing ?? undefined)
    if (!candidate) throw new Error('No detected project matches --preset/--directory')
    succeedSpinner(`${candidate.label} (${candidate.confidence}): ${candidate.reason}`)

    let target: { id: number; slug: string }
    let environment: EnvironmentResponse
    if (existing) {
      await syncBuildConfig(existing, candidate)
      target = existing

      const environments = await getEnvironments({ client, path: { project_id: existing.id } })
      if (environments.error) {
        const why = environments.response?.status === 403
          ? refusal(environments.error)
          : getErrorMessage(environments.error)
        throw new Error(`Could not list the environments of project "${existing.slug}": ${why}`)
      }
      const environmentList = Array.isArray(environments.data) ? environments.data : []
      environment = selectEnvironment(environmentList, options.environment, existing.slug)
      info(`Deploying into ${existing.slug} (${environment.name})`)
    } else {
      const name = slugName(options.name || inspection.suggestedName || basename(sourcePath))
      startSpinner(`Creating project ${name}...`)
      const created = await createProject({
        client,
        body: {
          name,
          directory: candidate.directory,
          main_branch: 'main',
          preset: candidate.preset,
          source_type: candidate.isStatic ? 'static_files' : 'uploaded_source',
          automatic_deploy: false,
          storage_service_ids: [],
          preset_config:
            candidate.preset === 'docker-compose' && candidate.composePath
              ? { composePath: candidate.composePath }
              : undefined,
        },
      })
      if (created.error || !created.data) throw new Error(JSON.stringify(created.error || 'Project creation returned no data'))
      // Set only for projects this command created — the rollback below must
      // never delete a project the user already had.
      projectId = created.data.id
      target = created.data

      const environments = await getEnvironments({ client, path: { project_id: projectId } })
      const environmentList = Array.isArray(environments.data) ? environments.data : []
      const firstEnvironment = environmentList.find((item) => item.name === 'production') || environmentList[0]
      if (!firstEnvironment) throw new Error('Created project has no environment')
      environment = firstEnvironment
      succeedSpinner(`Created ${created.data.slug}`)
    }

    startSpinner(candidate.isStatic ? 'Uploading static site...' : 'Uploading source and starting deployment...')
    let deployment: StartedDeployment
    if (candidate.isStatic) {
      const upload = await fetch(`${apiUrl}/projects/${target.id}/upload/static`, {
        method: 'POST', headers, body: archiveForm(archive),
      })
      if (!upload.ok) throw new Error(await upload.text())
      const bundle = (await upload.json()) as { id: number }
      const response = await fetch(
        `${apiUrl}/projects/${target.id}/environments/${environment.id}/deploy/static`,
        {
          method: 'POST',
          headers: { ...headers, 'Content-Type': 'application/json' },
          body: JSON.stringify({ static_bundle_id: bundle.id }),
        },
      )
      if (!response.ok) throw new Error(await response.text())
      deployment = (await response.json()) as { id: number; slug: string }
    } else {
      deployment = await deployUploadedSource({
        projectId: target.id,
        environmentId: environment.id,
        archive,
        uploadRequestId: randomUUID(),
      })
    }
    // Following the deployment can take minutes: free the disk space first.
    cleanup()
    const dashboard = `${config.get('apiUrl').replace(/\/api\/?$/, '')}/projects/${target.slug}/deployments/${deployment.id}`
    if (deploymentEndedUnsuccessfully(deployment)) {
      // A lost answer recovered by lookup can find the upload's deployment
      // already ended: it failed before it started. Report it, `--no-wait`
      // included, instead of calling it running.
      failSpinner(`Deployment ${deployment.slug} ${deployment.state} before it started`)
      if (deployment.failureDetail) warning(`Reason: ${deployment.failureDetail}`)
      info(`Dashboard: ${dashboard}`)
      process.exitCode = 1
      return
    }
    succeedSpinner(`Deployment started: ${deployment.slug}`)
    info(`Dashboard: ${dashboard}`)
    if (options.wait !== false) {
      const result = await watchDeployment({
        projectId: target.id,
        deploymentId: deployment.id,
        timeoutSecs: Number(options.timeout || '600'),
        projectName: target.slug,
        staticFiles: candidate.isStatic,
      })
      markDeploymentResult(result)
    } else {
      success('Source deployment is running in the background.')
    }
  } catch (error) {
    failSpinner('Drop failed')
    if (projectId) await removeIncompleteProject(projectId, error)
    if (isUnreadable(error)) {
      throw new Error(
        'The archive changed or could no longer be read while it was uploaded. Nothing was deployed; drop it again',
        { cause: error }
      )
    }
    throw error
  } finally {
    cleanup()
  }
}

/**
 * After a failed drop, remove the project this command created for it,
 * unless the upload's outcome is unknown: the upload may have started a
 * deployment there, which removing the project would remove too.
 */
export async function removeIncompleteProject(
  projectId: number,
  error: unknown,
  remove: (id: number) => Promise<{ error?: unknown }> = (id) =>
    deleteProject({ client, path: { id } }),
): Promise<void> {
  if (error instanceof UploadOutcomeUnknownError) {
    warning(
      `Kept project ${projectId}: the upload's outcome is unknown, and it may have started a deployment there. Check the project before dropping again.`
    )
    return
  }
  const deleted = await remove(projectId)
  if (deleted.error) warning(`Could not remove incomplete project ${projectId}`)
  else info(`Removed incomplete project ${projectId}`)
}

/** A deployment a drop started, as the server reports it. */
export type StartedDeployment = {
  id: number
  slug: string
  state?: string
  /**
   * Why the upload's deployment ended before it started, when the server
   * said so in its answer to the upload (a Problem's detail) and a lookup
   * then confirmed the deployment ended.
   */
  failureDetail?: string
}

type SourceUploadResult = {
  data?: StartedDeployment
  error?: unknown
  response?: { status: number }
}

/**
 * What a Problem Details answer says went wrong: its `detail`, else its
 * `title`. `undefined` for anything that is not a Problem with either.
 */
export function problemDetail(error: unknown): string | undefined {
  if (typeof error !== 'object' || error === null) return undefined
  const { detail, title } = error as { detail?: unknown; title?: unknown }
  if (typeof detail === 'string' && detail.trim()) return detail
  if (typeof title === 'string' && title.trim()) return title
  return undefined
}

/** Whether `deployment` has already ended without succeeding. */
export function deploymentEndedUnsuccessfully(deployment: StartedDeployment): boolean {
  return deployment.state === 'failed' || deployment.state === 'cancelled'
}

/**
 * The upload's answer was lost and no lookup found the deployment it may have
 * started: it may have started one, or not. A lookup's 404 only says no
 * deployment holds the upload's ID yet; the upload can still be validating
 * the archive or waiting for the environment, and commit after the last
 * lookup. Nothing it may have created is removed.
 */
export class UploadOutcomeUnknownError extends Error {
  constructor(
    readonly uploadRequestId: string,
    cause: unknown,
    /** Whether a lookup answered that no deployment holds the ID yet. */
    readonly notFoundYet = false
  ) {
    const reason = cause instanceof Error ? cause.message : String(cause)
    super(
      notFoundYet
        ? `The source upload's answer was lost (${reason}) and the server had no deployment for upload ${uploadRequestId} yet; the upload may still start one`
        : `The source upload's answer was lost (${reason}) and the server could not be asked whether upload ${uploadRequestId} started a deployment`
    )
    this.name = 'UploadOutcomeUnknownError'
  }
}

export interface DeployUploadedSourceOptions {
  projectId: number
  environmentId: number
  archive: Blob
  /** Sent with the upload and stored on the deployment it starts. */
  uploadRequestId: string
  attempts?: number
  delayMs?: number
  /** Deadline of one recovery lookup, response body included. */
  lookupTimeoutMs?: number
  upload?: (options: {
    projectId: number
    environmentId: number
    archive: Blob
    uploadRequestId: string
  }) => Promise<SourceUploadResult>
  lookup?: (
    path: {
      project_id: number
      environment_id: number
      upload_request_id: string
    },
    signal: AbortSignal
  ) => Promise<{ data?: StartedDeployment; response?: { status: number } }>
}

/**
 * Run `operation` with an abort signal that fires after `timeoutMs`, and
 * settle with `undefined` at that deadline even if the operation ignores the
 * signal, so a silent or endlessly streaming answer cannot hold the caller.
 */
async function withDeadline<T>(
  operation: (signal: AbortSignal) => Promise<T>,
  timeoutMs: number
): Promise<T | undefined> {
  const controller = new AbortController()
  let timer: ReturnType<typeof setTimeout> | undefined
  const deadline = new Promise<undefined>((resolveDeadline) => {
    timer = setTimeout(() => {
      controller.abort()
      resolveDeadline(undefined)
    }, timeoutMs)
  })
  try {
    return await Promise.race([operation(controller.signal).catch(() => undefined), deadline])
  } finally {
    clearTimeout(timer)
  }
}

/**
 * Upload a source archive and start its deployment.
 *
 * The upload carries a client-generated `upload_request_id`. The server
 * stores the bundle and commits the deployment before it answers, so a lost
 * answer (a dropped connection, a timeout, a proxy's 5xx) does not mean
 * nothing started. Before reporting a failure, ask the server for the
 * deployment this exact upload started, by ID; only a definite refusal of
 * the upload itself (a 4xx) is a known failure. When no lookup finds the
 * deployment the outcome stays unknown, a lookup's 404 included: it means
 * "not committed yet", not "will never be".
 */
export async function deployUploadedSource(
  options: DeployUploadedSourceOptions
): Promise<StartedDeployment> {
  const upload =
    options.upload ??
    (async ({ projectId, environmentId, archive, uploadRequestId }) =>
      deployFromUploadedSource({
        client,
        path: { project_id: projectId, environment_id: environmentId },
        query: { upload_request_id: uploadRequestId },
        body: { file: archive },
        bodySerializer: () => archiveForm(archive),
      }))
  const lookup =
    options.lookup ??
    (async (path, signal) => {
      const { data, response } = await getSourceDeploymentByUploadRequestId({
        client,
        path,
        signal,
      })
      return { data, response: response ? { status: response.status } : undefined }
    })

  let result: SourceUploadResult | undefined
  let failure: unknown
  try {
    result = await upload(options)
  } catch (error) {
    failure = error
  }
  if (result?.data) return result.data
  const status = result?.response?.status
  if (status !== undefined && status >= 400 && status < 500) {
    // The server answered and refused: nothing was started.
    throw new Error(JSON.stringify(result?.error ?? `Deployment failed with HTTP ${status}`))
  }
  // The archive could not be read to its end, so the server never had all of it.
  if (isUnreadable(failure ?? result?.error)) throw failure ?? result?.error
  failure ??= new Error(JSON.stringify(result?.error ?? 'Deployment returned no data'))

  const attempts = options.attempts ?? 4
  const delayMs = options.delayMs ?? 3_000
  const lookupTimeoutMs = options.lookupTimeoutMs ?? 15_000
  // Whether any lookup answered that no deployment holds the ID yet (404).
  // It only changes the message: the upload may still commit afterwards.
  let notFoundYet = false
  for (let attempt = 0; attempt < attempts; attempt++) {
    if (attempt > 0) await new Promise((resolveDelay) => setTimeout(resolveDelay, delayMs))
    // A lookup that does not answer in time counts as a failed one.
    const found = await withDeadline(
      (signal) =>
        lookup(
          {
            project_id: options.projectId,
            environment_id: options.environmentId,
            upload_request_id: options.uploadRequestId,
          },
          signal
        ),
      lookupTimeoutMs
    )
    if (found?.data) {
      // The server answered the upload with a Problem and the deployment it
      // committed has since ended: that Problem is why. Keep it, so the
      // failure is explained rather than only announced.
      const detail = problemDetail(result?.error)
      if (detail && deploymentEndedUnsuccessfully(found.data)) {
        return { ...found.data, failureDetail: detail }
      }
      return found.data
    }
    if (found?.response?.status === 404) notFoundYet = true
  }
  throw new UploadOutcomeUnknownError(options.uploadRequestId, failure, notFoundYet)
}
