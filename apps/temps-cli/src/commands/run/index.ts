// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps run <agent> [args…]`: run a coding agent in a sandbox as if it were
 * installed locally.
 *
 *     temps run claude                      # interactive, in this directory's sandbox
 *     temps run claude -- -p "fix the tests" --output-format stream-json
 *     temps run -- codex exec "add a README"
 *
 * The first run for a directory creates a persistent sandbox and uploads the
 * working tree; later runs reuse it. When the agent exits, its changes are
 * applied back to the local checkout (`--no-pull` to skip, `temps sandbox
 * pull` to do it by hand). The agent's credential comes from your
 * environment (`CLAUDE_CODE_OAUTH_TOKEN` for Claude Code) and reaches only
 * the agent process.
 *
 * Because it behaves like the agent binary (same arguments, same stdio, same
 * exit code), tools that launch agents — Paseo's launch wrap, a `claude`
 * shim on PATH — can point at it unchanged.
 */

import { randomBytes } from 'node:crypto'
import { isIPv4 } from 'node:net'
import { existsSync, readFileSync, realpathSync, rmSync, statSync } from 'node:fs'
import { basename, relative, resolve } from 'node:path'
import type { Command } from 'commander'

import { requireAuthTarget } from '../../config/store.js'
import { normalizeApiUrl } from '../../lib/api-client.js'
import { readApiError, SandboxApiError } from '../sandbox/index.js'
import { sandboxUrl } from '../sandbox/url.js'
import { agentArgs, agentSpec, missingCredentialWarning, sessionEnv } from './agents.js'
import { CREATE_TIMEOUT_MS, DEFAULT_REQUEST_TIMEOUT_MS, fetchWithDeadline, TRANSFER_TIMEOUT_MS } from './deadline.js'
import { PathRewriter, sameInJsonString } from './path-map.js'
import { PIPE_HELPER, pipeHelperFile } from './pipe.js'
import { outputLimits, runAgentSession, type SessionResult, STOP_GRACE_MS, surviveClosedReaders } from './session.js'
import { applyingFiles, conflictPatchFile, type SandboxOps, syncOnce } from './sync.js'
import {
  advanceScript,
  baselineScript,
  branchMismatch,
  buildRemoteCommand,
  buildUploadBundle,
  commandFile,
  commandScript,
  explicitSandboxMismatch,
  filePieces,
  identifyWorkspace,
  launchCommand,
  linkSandbox,
  LockTimeoutError,
  newTabId,
  pendingSyncFile,
  pullLockFile,
  READY_MARKER,
  SESSION_TOKEN_VAR,
  readState,
  remoteDir,
  shq,
  stageForcedScript,
  stopScript,
  updateState,
  withFileLock,
  workspaceLockFile,
  type WorkspaceIdentity,
} from './workspace.js'

export interface Api {
  baseUrl: string
  apiKey: string
}

interface SandboxInfo {
  id: string
  status: string
  cwd: string
  lifecycle?: string
}

interface ExecResult {
  exit_code: number
  stdout: string
  stderr: string
}

export interface RunOptions {
  sandbox?: string
  new?: boolean
  upload?: boolean
  bypass?: boolean
  pull?: boolean
  env?: string[]
  image?: string
  backend?: string
  tab?: string
  workspace?: string
  syncEvery?: string
  pathMap?: boolean
  allowPlaintext?: boolean
}

const log = (msg: string) => process.stderr.write(`${msg}\n`)

/** How long the end of a run waits for an in-flight periodic sync. */
const FINAL_SYNC_WAIT_MS = 60_000

/**
 * The server and its key, read from one snapshot of the active context: read
 * separately, a context switch in between would send one server's key to
 * another.
 */
export async function api(): Promise<Api> {
  const { apiUrl, apiKey } = await requireAuthTarget()
  return { baseUrl: normalizeApiUrl(apiUrl), apiKey }
}

async function request<T>(
  a: Api,
  path: string,
  init: RequestInit = {},
  timeoutMs = DEFAULT_REQUEST_TIMEOUT_MS,
): Promise<T | null> {
  const headers = new Headers(init.headers)
  headers.set('Authorization', `Bearer ${a.apiKey}`)
  if (init.body) headers.set('Content-Type', 'application/json')
  const label = `${init.method ?? 'GET'} /v1/sandboxes${path.split('?')[0]}`
  const res = await fetchWithDeadline(sandboxUrl(a.baseUrl, path), { ...init, headers }, timeoutMs, label)
  if (res.status === 404) return null
  if (!res.ok) throw await readApiError(res)
  if (res.status === 204) return {} as T
  return (await res.json()) as T
}

async function getSandbox(a: Api, id: string): Promise<SandboxInfo | null> {
  const res = await request<{ sandbox: SandboxInfo }>(a, `/${encodeURIComponent(id)}`)
  return res?.sandbox ?? null
}

async function exec(a: Api, id: string, script: string, signal?: AbortSignal): Promise<ExecResult> {
  const res = await request<ExecResult>(
    a,
    `/${encodeURIComponent(id)}/exec`,
    { method: 'POST', body: JSON.stringify({ cmd: ['sh', '-c', script] }), signal },
    TRANSFER_TIMEOUT_MS,
  )
  if (!res) throw new Error(`Sandbox ${id} not found`)
  return res
}

async function readFile(a: Api, id: string, path: string, signal?: AbortSignal): Promise<Buffer> {
  // api-coverage: GET /v1/sandboxes/{id}/fs/read
  const res = await request<{ contents_b64: string }>(
    a,
    `/${encodeURIComponent(id)}/fs/read?path=${encodeURIComponent(path)}`,
    { signal },
    TRANSFER_TIMEOUT_MS,
  )
  if (!res) throw new Error(`${path} not found in sandbox ${id}`)
  return Buffer.from(res.contents_b64, 'base64')
}

async function writeFile(a: Api, id: string, path: string, contents: Buffer): Promise<void> {
  const res = await request(
    a,
    `/${encodeURIComponent(id)}/fs/write`,
    { method: 'POST', body: JSON.stringify({ path, contents_b64: contents.toString('base64'), mode: 0o600 }) },
    TRANSFER_TIMEOUT_MS,
  )
  if (res === null) throw new Error(`Sandbox ${id} not found while uploading ${path}`)
}

function sandboxName(ws: WorkspaceIdentity): string {
  const revision = ws.branch ?? (ws.detachedAt ? ws.detachedAt.slice(0, 12) : null)
  const raw = `run-${basename(ws.root)}${revision ? `-${revision}` : ''}`
  return raw.replace(/[^A-Za-z0-9-]+/g, '-').slice(0, 60)
}

/** Send the working tree and a one-commit `.git`, unpack them, record the baseline. */
async function upload(a: Api, sbx: SandboxInfo, ws: WorkspaceIdentity, setup?: SetupProgress): Promise<void> {
  const started = Date.now()
  const bundle = buildUploadBundle(ws)
  // An interruption exits without waiting for this function: it removes
  // the local copy of the checkout itself.
  if (setup) setup.disposeLocal = bundle.dispose
  try {
    // Under the sandbox user's home: `/fs/write` gives files there to that
    // user, while elsewhere they belong to root and `exec` (which runs as the
    // sandbox user) could not read them back.
    const staging = '/home/temps/.cache/temps-run/upload'
    const mib = (file: string) => (statSync(file).size / 1024 / 1024).toFixed(1)
    const sizes = [`${mib(bundle.tree)} MiB of files`]
    if (bundle.gitDir) sizes.push(`${mib(bundle.gitDir)} MiB of git history`)
    log(`temps run: uploading ${sizes.join(' and ')}…`)
    // One piece in memory at a time, read from the archive files.
    const archives: Array<[string, string]> = [['tree', bundle.tree]]
    if (bundle.gitDir) archives.push(['git', bundle.gitDir])
    for (const [name, file] of archives) {
      let i = 0
      for (const piece of filePieces(file)) {
        await writeFile(a, sbx.id, `${staging}/${name}.${String(i++).padStart(4, '0')}`, piece)
      }
    }

    const script = unpackScript(staging, sbx.cwd, bundle.gitDir !== null)
    const res = await exec(a, sbx.id, script)
    if (res.exit_code !== 0) {
      throw new Error(`Unpacking the workspace in ${sbx.id} failed (exit ${res.exit_code}): ${res.stderr.trim()}`)
    }
    log(`temps run: workspace ready in ${((Date.now() - started) / 1000).toFixed(1)}s`)
  } finally {
    bundle.dispose()
    if (setup) setup.disposeLocal = undefined
  }
}

/**
 * Shell that unpacks an upload staged in `staging` into `wd` and records the
 * first sync point. Every step is fatal on its own (`set -e` ignores the
 * left side of `&&`), and a checkout uploaded with its `.git` must end up
 * a repository: otherwise the baseline would take it for a plain directory
 * and the sandbox could never sync.
 */
export function unpackScript(staging: string, wd: string, withGit: boolean): string {
  const dir = shq(wd)
  return [
    'set -e',
    `mkdir -p ${dir}`,
    // -P: GNU tar otherwise writes a mode-000 placeholder for each symlink
    // whose target contains `..` and swaps the link in at the end, which
    // fails on some bind mounts. The archive is ours, built from
    // `git ls-files`, so member names are relative and never contain `..`.
    // The directory quoted, the pieces' glob outside the quotes.
    `cat ${shq(staging)}/tree.* | tar -xzPf - -C ${dir}`,
    ...(withGit
      ? [
          `cat ${shq(staging)}/git.* | tar -xzPf - -C ${dir}`,
          `test -d ${dir}/.git || { echo "the upload's .git did not unpack" >&2; exit 7; }`,
          `git -C ${dir} reset -q`,
          stageForcedScript(wd),
        ]
      : []),
    `rm -rf ${shq(staging)}`,
    baselineScript(wd),
  ].join('\n')
}

/** Find this directory's sandbox, or create and seed one. */
export async function resolveSandbox(
  a: Api,
  ws: WorkspaceIdentity,
  opts: RunOptions,
): Promise<{ sbx: SandboxInfo; managed: boolean; unseeded?: boolean }> {
  if (opts.sandbox) {
    const sbx = await getSandbox(a, opts.sandbox)
    if (!sbx) throw new Error(`Sandbox ${opts.sandbox} not found`)
    // Only a sandbox seeded from this checkout mirrors its directories; any
    // other (one made with --no-upload, someone else's) starts in its own
    // working directory.
    const mirrors = ws.isGit && explicitSandboxMismatch(readState(), opts.sandbox, ws) === null
    // Named explicitly or not, this directory's own sandbox syncs back.
    const managed = mirrors && linkedTo(ws, sbx.id)
    if (!managed) {
      const why = mirrors
        ? `sandbox ${sbx.id} was replaced as this directory's sandbox`
        : `sandbox ${sbx.id} does not belong to this checkout`
      if (opts.syncEvery !== undefined) {
        throw new Error(`--sync-every cannot be used here: ${why}, so its changes are not applied automatically.`)
      }
      if (opts.pull !== false) {
        log(
          `temps run: ${why}; the agent's changes stay in the sandbox` +
            (mirrors ? `. Apply them with \`temps sandbox pull --sandbox ${sbx.id}\`.` : '.'),
        )
      }
    }
    return { sbx, managed, unseeded: !mirrors }
  }
  // One setup per workspace at a time: a second `temps run` started while
  // the first is still uploading waits for it and reuses its sandbox.
  return withFileLock(workspaceLockFile(ws.key), () => findOrCreate(a, ws, opts), {
    timeoutMs: 30 * 60 * 1000,
    onWait: () => log('temps run: another temps run is setting up this directory\'s sandbox; waiting for it…'),
  })
}

async function findOrCreate(
  a: Api,
  ws: WorkspaceIdentity,
  opts: RunOptions,
): Promise<{ sbx: SandboxInfo; managed: boolean; unseeded?: boolean }> {
  const known = readState()[ws.key]
  if (known && !opts.new) {
    const sbx = await getSandbox(a, known.sandboxId)
    if (sbx && sbx.status !== 'destroyed' && sbx.status !== 'failed') return { sbx, managed: true }
    log(`temps run: sandbox ${known.sandboxId} for this directory is gone; creating a new one`)
  }

  // From here until the sandbox is linked, nothing else would ever reuse or
  // remove it: an interruption (Ctrl-C, a launcher closing) removes it
  // before exiting, even while it is still being created.
  const setup: SetupProgress = { created: undefined, creating: Promise.resolve(), cancelled: false }
  const guard = onInterrupt(
    async () => {
      // First, so the setup still running alongside stops at its next step
      // and never links this directory to the sandbox being removed.
      setup.cancelled = true
      // The archives hold a copy of the checkout; gone before we exit.
      setup.disposeLocal?.()
      log('temps run: interrupted while setting up the sandbox; removing it…')
      if (!setup.created) {
        // Still being created: wait for it (bounded by the create request's
        // own deadline), or it would be left running with nobody knowing it.
        log('temps run: waiting for the sandbox being created, to remove it (Ctrl-C again to stop waiting)…')
        await setup.creating.catch(() => undefined)
      }
      if (setup.created) log(`temps run: ${await removeNewSandbox(a, setup.created.id)}`)
    },
    () =>
      log(
        setup.created
          ? `temps run: left without removing ${setup.created.id}; remove it with \`temps sandbox rm ${setup.created.id}\`.`
          : 'temps run: left before the sandbox was created; if one appears in `temps sandbox list`, remove it with `temps sandbox rm`.',
      ),
  )
  try {
    return await createAndSeed(a, ws, opts, setup)
  } catch (err) {
    // Interrupted: the handler is removing the sandbox and then exits; do
    // not let this error end the process first.
    if (setup.cancelled) {
      await guard.cleanedUp
      throw new SetupCancelled()
    }
    throw err
  } finally {
    guard.dispose()
  }
}

/** What {@link createAndSeed} has done so far, for cleaning up after an interruption. */
interface SetupProgress {
  created: SandboxInfo | undefined
  creating: Promise<unknown>
  /** Set by the interrupt handler: setup stops and publishes nothing. */
  cancelled: boolean
  /** Removes the local upload archives while an upload is in progress. */
  disposeLocal?: () => void
}

/** Thrown inside setup once it was interrupted; the interrupt handler removes the sandbox. */
class SetupCancelled extends Error {
  constructor() {
    super('temps run: setup was interrupted')
  }
}

/** Remove a sandbox this run created and never linked; the same call as `temps sandbox rm`. */
async function removeNewSandbox(a: Api, id: string): Promise<string> {
  const removed = await request(a, `/${encodeURIComponent(id)}/stop`, { method: 'POST' }).then(
    () => true,
    () => false,
  )
  return removed
    ? `Removed the new sandbox ${id}.`
    : `Could not remove the new sandbox ${id}; remove it with \`temps sandbox rm ${id}\`.`
}

/** How long to wait for a create whose answer was lost before giving up on removing it. */
export const LOST_CREATE_WAIT_MS = 60_000
/** How long to keep asking about a create the server has no record of yet. */
export const UNSEEN_CREATE_WAIT_MS = 10_000
const LOST_CREATE_POLL_MS = 2_000

interface CreationStatus {
  sandbox_id?: string | null
  status?: 'running' | 'succeeded' | 'failed'
}

/**
 * Find the sandbox a create made after its answer was lost, by the
 * `creation_id` this run sent, and remove it: it was never linked, so
 * nothing would ever use or remove it otherwise. Waits (bounded) for a
 * create still running, since a sandbox cannot be removed mid-create.
 * Returns what happened, for the error report. The server's lookup cannot
 * prove a create never happened (an unknown id and a record past its
 * retention both read as 404, and a create may not be registered yet), so
 * no record means an unconfirmed outcome, never "nothing was created".
 */
export async function settleLostCreate(
  a: Api,
  creationId: string,
  opts: { waitMs?: number; unseenWaitMs?: number; pollMs?: number } = {},
): Promise<string> {
  const started = Date.now()
  const deadline = started + (opts.waitMs ?? LOST_CREATE_WAIT_MS)
  const unseenDeadline = started + (opts.unseenWaitMs ?? UNSEEN_CREATE_WAIT_MS)
  const unknown =
    `Could not confirm whether the server created the sandbox (create ${creationId}); if \`temps sandbox list\` ` +
    'shows one you did not expect, remove it with `temps sandbox rm <id>`.'
  let last: CreationStatus | undefined
  // Every request and pause ends by the deadline that applies, so a server
  // that accepts a lookup and never answers cannot stretch it.
  const left = () => (last ? deadline : unseenDeadline) - Date.now()
  while (left() > 0) {
    // api-coverage: GET /v1/sandboxes/creations/{creation_id}
    const seen = await request<CreationStatus>(
      a,
      `/creations/${encodeURIComponent(creationId)}`,
      {},
      Math.min(DEFAULT_REQUEST_TIMEOUT_MS, left()),
    ).then(
      (r) => r,
      () => undefined,
    )
    if (seen) last = seen
    if (last && last.status !== 'running') break
    await new Promise((r) => setTimeout(r, Math.max(0, Math.min(opts.pollMs ?? LOST_CREATE_POLL_MS, left()))))
  }
  if (!last) return unknown
  if (last.status === 'failed' && !last.sandbox_id) return 'The create failed on the server; no sandbox was left.'
  if (!last.sandbox_id) return unknown
  // Its id exists before its container does: a stop now can find nothing to
  // stop and still succeed, and the create would then start it anyway.
  if (last.status === 'running') {
    return (
      `The server is still creating sandbox ${last.sandbox_id}; remove it with ` +
      `\`temps sandbox rm ${last.sandbox_id}\` once it is ready.`
    )
  }
  return removeNewSandbox(a, last.sandbox_id)
}

/** Exits the process; replaced in tests. */
export const processControl = {
  exit(code: number): void {
    process.exit(code)
  },
}

/**
 * Run `cleanup` and exit on SIGINT, SIGTERM or SIGHUP until disposed: the
 * setup steps before the agent's session installs its own handlers.
 */
function onInterrupt(cleanup: () => Promise<void>, onGiveUp: () => void): { dispose(): void; cleanedUp: Promise<void> } {
  let markCleanedUp: () => void = () => undefined
  const cleanedUp = new Promise<void>((r) => {
    markCleanedUp = r
  })
  const signals: NodeJS.Signals[] = ['SIGINT', 'SIGTERM', 'SIGHUP']
  let firedAt = 0
  let code = 1
  const handler = (signal: NodeJS.Signals) => {
    if (firedAt) {
      // The same signal delivered twice at once is not the user insisting.
      if (Date.now() - firedAt < 1000) return
      onGiveUp()
      processControl.exit(code)
      return
    }
    firedAt = Date.now()
    code = signal === 'SIGINT' ? 130 : signal === 'SIGHUP' ? 129 : 143
    void cleanup()
      .catch(() => undefined)
      .finally(() => {
        markCleanedUp()
        processControl.exit(code)
      })
  }
  for (const s of signals) process.on(s, handler)
  return {
    dispose() {
      for (const s of signals) process.removeListener(s, handler)
    },
    cleanedUp,
  }
}

async function createAndSeed(
  a: Api,
  ws: WorkspaceIdentity,
  opts: RunOptions,
  setup: SetupProgress,
): Promise<{ sbx: SandboxInfo; managed: boolean; unseeded?: boolean }> {
  if (opts.upload === false && opts.syncEvery !== undefined) {
    throw new Error(
      '--sync-every cannot be used with --no-upload: a new sandbox without this checkout has nothing to sync back to it.',
    )
  }
  log(`temps run: creating a sandbox for ${ws.root}${ws.branch ? ` (${ws.branch})` : ''}…`)
  const body: Record<string, unknown> = { lifecycle: 'workspace', name: sandboxName(ws) }
  if (opts.image) body.image = opts.image
  if (opts.backend) body.backend = opts.backend
  // Ours alone (random, and creates are tracked per user), so a create
  // whose answer never arrived can still be found and removed.
  const creationId = `temps-run-${randomBytes(12).toString('hex')}`
  body.creation_id = creationId
  const creating = request<{ sandbox: SandboxInfo }>(
    a,
    '',
    { method: 'POST', body: JSON.stringify(body) },
    CREATE_TIMEOUT_MS,
  ).then(
    (created) => {
      setup.created = created?.sandbox
      return created
    },
    async (err: Error) => {
      // A request the server turned down created nothing. Anything else (a
      // timeout, a dropped connection, a gateway error) may have: the
      // server finishes a create even when its caller is gone.
      if (err instanceof SandboxApiError && err.status >= 400 && err.status < 500) throw err
      throw new Error(`${err.message}\n${await settleLostCreate(a, creationId)}`)
    },
  )
  setup.creating = creating
  const created = await creating
  if (!created) throw new Error('Creating the sandbox returned 404; is this server new enough?')
  const sbx = created.sandbox
  const notCancelled = () => {
    if (setup.cancelled) throw new SetupCancelled()
  }
  notCancelled()
  if (opts.upload === false) {
    // Not seeded: no checkout and no sync point, so it is neither linked to
    // this directory (a later run would reuse it instead of uploading) nor
    // synced back.
    log(
      `temps run: created ${sbx.id} without uploading; it is not linked to this directory and nothing ` +
        `syncs back. Reuse it with --sandbox ${sbx.id}.`,
    )
    return { sbx, managed: false, unseeded: true }
  }
  // The checkout must stay on the revision this sandbox is for: switching
  // branches meanwhile would seed it with one branch's files under the
  // other's name. Checked before the upload reads it and again before the
  // link is saved.
  const stillOnRevision = () => {
    const moved = branchMismatch(ws, sbx.id)
    if (moved) throw new Error(`The checkout changed while the sandbox was being set up: ${moved}`)
  }
  // The directory is linked to it only once it is ready to use, so a
  // failure in any step removes it and lets the next run start clean.
  try {
    // Under the workspace's sync lock, so no sync from the sandbox being
    // replaced (`--new`) changes the checkout between the snapshot uploaded
    // here and the moment the link points at the new one: such a change
    // would be recorded as synced by the old sandbox and missing from the
    // new one. Syncs that come later see they were replaced and stop.
    await withFileLock(
      pullLockFile(ws.key),
      async () => {
        notCancelled()
        stillOnRevision()
        await upload(a, sbx, ws, setup)
        notCancelled()
        stillOnRevision()
        await updateState((state) => {
          // Checked under the state lock, the last moment before publishing.
          notCancelled()
          state[ws.key] = linkSandbox(state[ws.key], {
            sandboxId: sbx.id,
            root: ws.root,
            branch: ws.branch,
            apiUrl: a.baseUrl,
            createdAt: new Date().toISOString(),
          })
        })
      },
      {
        timeoutMs: 10 * 60 * 1000,
        onWait: () => log('temps run: waiting for a sync of this workspace to finish before uploading it…'),
      },
    )
  } catch (err) {
    // An interrupted setup is cleaned up by the interrupt handler, once;
    // a step it cut short (an upload to a sandbox being removed) fails as
    // part of that, not as an error of its own.
    if (setup.cancelled) throw new SetupCancelled()
    // A failure after the link was saved (releasing a lock) leaves a
    // working setup: the sandbox is this directory's now, so removing it
    // would leave the link pointing at nothing.
    if (linkedTo(ws, sbx.id)) {
      log(`temps run: ${(err as Error).message} (after linking ${sbx.id} to this directory; it is kept and used).`)
      return { sbx, managed: true }
    }
    throw new Error(`${(err as Error).message}\n${await removeNewSandbox(a, sbx.id)}`)
  }
  return { sbx, managed: true }
}

/**
 * Apply the sandbox's changes to the local checkout. One sync per workspace
 * at a time across processes (see `pullLockFile`); a periodic sync that
 * finds another one running skips this round instead of queueing.
 */
async function pull(
  a: Api,
  sbx: SandboxInfo,
  ws: WorkspaceIdentity,
  {
    quiet = false,
    automatic = false,
    implicit = false,
    signal,
  }: { quiet?: boolean; automatic?: boolean; implicit?: boolean; signal?: AbortSignal } = {},
): Promise<boolean> {
  try {
    const ops: SandboxOps = {
      exec: (script, mustFinish) =>
        exec(a, sbx.id, script, !signal ? undefined : mustFinish ? AbortSignal.timeout(STOP_GRACE_MS) : signal),
      readFile: (path) => readFile(a, sbx.id, path, signal),
    }
    const sync = async () => {
      if (implicit) requireStillLinked(ws, sbx.id)
      return syncOnce(ops, {
        ws,
        sandboxId: sbx.id,
        workDir: sbx.cwd,
        quiet,
        log,
        pendingFile: pendingSyncFile(sbx.id),
        // A run whose sandbox was replaced (`--new`) stops syncing on its own:
        // two sandboxes must not both write into one checkout.
        superseded: automatic ? () => supersededBy(ws, sbx.id) : undefined,
        signal,
      })
    }
    return await withFileLock(pullLockFile(ws.key), sync, {
      timeoutMs: quiet ? 0 : 10 * 60 * 1000,
      onWait: quiet ? undefined : () => log('temps run: waiting for another sync of this workspace to finish…'),
    })
  } catch (e) {
    if (quiet && e instanceof LockTimeoutError) return false
    throw e
  }
}

/** Whether the registry links `ws` to `sandboxId`; false when it cannot be read. */
function linkedTo(ws: WorkspaceIdentity, sandboxId: string): boolean {
  try {
    return readState()[ws.key]?.sandboxId === sandboxId
  } catch {
    return false
  }
}

/**
 * For a command that took its sandbox from this directory's link: fails
 * when the link moved (`temps run --new`) before the command got the sync
 * lock. Links only change under that lock, so after this it holds.
 */
function requireStillLinked(ws: WorkspaceIdentity, sandboxId: string): void {
  const current = readState()[ws.key]?.sandboxId
  if (current === sandboxId) return
  throw new Error(
    `This directory's sandbox changed from ${sandboxId} to ${current ?? 'none'} meanwhile; nothing was done. ` +
      `Run the command again, or pass \`--sandbox ${sandboxId}\` for the previous one.`,
  )
}

/** The sandbox now linked to `ws` instead of `sandboxId`, or null while it is still the linked one. */
function supersededBy(ws: WorkspaceIdentity, sandboxId: string): string | null {
  const current = readState()[ws.key]?.sandboxId
  return current && current !== sandboxId ? current : null
}

function real(path: string): string {
  try {
    return realpathSync(path)
  } catch {
    return path
  }
}

/**
 * The workspace root as the caller spells it. Git reports the resolved
 * path (`/private/tmp/repo` on macOS), while a launcher may pass the one it
 * was given (`/tmp/repo`); output should use the caller's spelling.
 */
export function logicalRoot(given: string, gitRoot: string): string {
  const rel = relative(real(gitRoot), real(given))
  if (rel === '') return given
  if (!rel.startsWith('..') && given.endsWith(`/${rel}`)) return given.slice(0, -(rel.length + 1))
  return gitRoot
}

/** Local → sandbox mapping for every spelling of the root. */
function inboundPaths(gitRoot: string, logical: string, remote: string): PathRewriter {
  return new PathRewriter([gitRoot, logical, real(gitRoot)], remote)
}

/**
 * The agent to run in the sandbox. Launchers pass it as an absolute path on
 * *their* host (`/usr/local/bin/codex`), which means nothing in the sandbox:
 * only the name is kept. A relative path (`./scripts/agent`) names a file in
 * the checkout, which the sandbox has too, so it is kept as given.
 */
export function remoteAgentName(agent: string): string {
  return agent.startsWith('/') ? basename(agent) : agent
}

/**
 * Why the agent's credentials must not be sent to `baseUrl`, or null when
 * they may: over plain HTTP to another machine they would cross the network
 * readable by anyone on the path. Loopback is fine (a local or tunnelled
 * server).
 */
export function plaintextCredentialProblem(baseUrl: string, names: string[]): string | null {
  if (names.length === 0) return null
  let url: URL
  try {
    url = new URL(baseUrl)
  } catch {
    return null
  }
  if (url.protocol !== 'http:') return null
  const host = url.hostname.replace(/^\[|\]$/g, '')
  // Only an address that is loopback by itself: a name such as
  // `127.example.com` can resolve anywhere.
  if (host === 'localhost' || host === '::1' || (isIPv4(host) && host.startsWith('127.'))) return null
  return (
    `Refusing to send ${names.join(', ')} to ${url.origin} over plain HTTP: anyone on the network path could ` +
    'read them. Use an https:// API URL, or pass --allow-plaintext if this network is trusted.'
  )
}

/** Largest delay `setInterval` honours; anything above it fires at once. */
const MAX_TIMER_MS = 2 ** 31 - 1

/** `--sync-every` in seconds, or 0 when not given. */
export function parseSyncEvery(raw: string | undefined): number {
  if (raw === undefined) return 0
  const secs = Number(raw)
  if (raw.trim() === '' || !Number.isFinite(secs) || secs < 2 || secs * 1000 > MAX_TIMER_MS) {
    throw new Error(
      `--sync-every must be a number of seconds from 2 to ${Math.floor(MAX_TIMER_MS / 1000)} (got ${JSON.stringify(raw)})`,
    )
  }
  return secs
}

export async function runAction(agent: string, args: string[], opts: RunOptions): Promise<void> {
  surviveClosedReaders()
  const a = await api()
  // A launcher may start us from its own directory and name the workspace
  // explicitly (Paseo's daemon starts Codex's app-server that way).
  const cwd = opts.workspace ? resolve(opts.workspace) : process.cwd()
  const ws = identifyWorkspace(cwd, a.baseUrl)
  const spec = agentSpec(remoteAgentName(agent))
  const env = sessionEnv(spec, opts.env ?? [], process.env)
  const warning = missingCredentialWarning(agent, spec, env)
  if (warning) log(`temps run: ${warning}`)

  // Checked before anything is created: a bad option must not leave a
  // sandbox behind or replace this directory's link.
  const syncSecs = parseSyncEvery(opts.syncEvery)
  if (syncSecs > 0 && !ws.isGit) {
    throw new Error(
      `--sync-every needs a git checkout, and ${ws.root} is not in one: changes come back as git patches. ` +
        'Run `git init` there first, or leave out --sync-every (the changes then stay in the sandbox).',
    )
  }
  const plaintext = plaintextCredentialProblem(a.baseUrl, Object.keys(env))
  if (plaintext && !opts.allowPlaintext) throw new Error(plaintext)
  // Sent with the variables and checked by the command before the agent
  // starts: a server that predates session variables ignores them (and
  // would start the agent without the caller's credentials), and then the
  // token is missing too.
  const sessionToken = Object.keys(env).length > 0 ? randomBytes(12).toString('hex') : undefined
  if (sessionToken) env[SESSION_TOKEN_VAR] = sessionToken
  const { sbx, managed, unseeded } = await resolveSandbox(a, ws, opts)
  if (!ws.isGit && managed && opts.pull !== false) {
    log(
      `temps run: ${ws.root} is not in a git checkout, so the agent's changes are not applied here; they stay in ` +
        `${sbx.id} under ${sbx.cwd}. Copy a file out with \`temps sandbox fs read ${sbx.id} --path <file>\`, or run ` +
        '`git init` here before the next run to have changes come back.',
    )
  }
  const tab = opts.tab ?? newTabId()
  // This invocation's own name for its pid file: a stop (even one sent
  // before the command has written its pid) can only reach the process
  // this run started, never an earlier one on a reused tab or the program
  // of a tab it refused to join.
  const invocation = `${tab}-${randomBytes(4).toString('hex')}`
  const tty = process.stdin.isTTY === true && process.stdout.isTTY === true
  const unsafeRoot = [ws.root, logicalRoot(cwd, ws.root), real(ws.root), sbx.cwd].find((p) => !sameInJsonString(p))
  const mapPaths = !tty && opts.pathMap !== false && ws.root !== sbx.cwd && unsafeRoot === undefined
  if (!tty && opts.pathMap !== false && unsafeRoot !== undefined) {
    log(
      `temps run: not translating paths between this machine and the sandbox: ${JSON.stringify(unsafeRoot)} ` +
        'contains a character JSON escapes (", \\ or a control character), so the agent sees and prints sandbox paths.',
    )
  }
  const helper = tty ? undefined : pipeHelperFile(invocation)
  const cmd = buildRemoteCommand({
    // Nothing was uploaded to an unseeded sandbox, so a subdirectory of the
    // checkout does not exist there; start in its own directory.
    dir: unseeded ? sbx.cwd : remoteDir(sbx.cwd, ws.root, real(cwd)),
    binary: spec.binary,
    args: agentArgs(spec, args, opts.bypass !== false),
    tty,
    tab: invocation,
    sessionToken,
    helper,
  })

  // The pipe helper is written for each piped run under the run's own name,
  // so the helper it starts is the version this CLI speaks, whatever other
  // runs in the same sandbox write meanwhile.
  if (helper) await writeFile(a, sbx.id, helper, Buffer.from(PIPE_HELPER))
  // Per invocation, so a reattach never runs (or leaves behind) another's.
  const staged = commandFile(tab)
  await writeFile(a, sbx.id, staged, Buffer.from(commandScript(cmd)))

  // Started only once the sandbox confirms the agent launched, so no sync
  // touches the checkout for a run that never started (a refused
  // connection, a handshake still pending). Nothing between here and
  // `clearInterval` below throws: the session's own errors are caught.
  let syncing = false
  // Cancels a periodic sync still running when the run ends (see below).
  const syncCancel = new AbortController()
  let syncTimer: ReturnType<typeof setInterval> | null = null
  let launched = false
  const onLaunched = () => {
    launched = true
    if (syncTimer || !(managed && ws.isGit && syncSecs > 0)) return
    syncTimer = setInterval(() => {
      if (syncing) return
      syncing = true
      void pull(a, sbx, ws, { quiet: true, automatic: true, signal: syncCancel.signal })
        .catch((e: Error) => log(`temps run: sync failed: ${e.message}`))
        .finally(() => {
          syncing = false
        })
    }, syncSecs * 1000)
  }

  // A transport error ends the session like a lost connection: the
  // periodic sync stops and, if the agent had started, the final one still
  // runs; then the error is reported.
  let sessionError: Error | undefined
  // Set when a local reader stopped taking the agent's output.
  let outputPending: ((stallMs: number) => Promise<boolean>) | undefined
  const result = await runAgentSession({
    baseUrl: a.baseUrl,
    apiKey: a.apiKey,
    sandboxId: sbx.id,
    tab,
    cmd: launchCommand(staged),
    env,
    log,
    readyMarker: tty ? undefined : READY_MARKER,
    startMarker: tty ? READY_MARKER : undefined,
    onLaunched,
    onOutputPending: (drained) => {
      outputPending = drained
    },
    mapIn: mapPaths ? inboundPaths(ws.root, logicalRoot(cwd, ws.root), sbx.cwd) : undefined,
    mapOut: mapPaths ? new PathRewriter(sbx.cwd, logicalRoot(cwd, ws.root)) : undefined,
    mapErr: mapPaths ? new PathRewriter(sbx.cwd, logicalRoot(cwd, ws.root)) : undefined,
    stopRemote: async (signal = 'TERM') => {
      const res = await exec(a, sbx.id, stopScript(invocation, signal), AbortSignal.timeout(STOP_GRACE_MS)).catch(
        () => null,
      )
      return res?.stdout.trim() === 'stopped'
    },
  }).catch((e: Error): SessionResult => {
    sessionError = e
    return { code: 1, programExited: false, detached: false, lost: true, launched }
  })

  if (syncTimer) clearInterval(syncTimer)
  // The command removes its file when it runs; when it never ran (a tab
  // that already existed, a connection that failed) the file, with the
  // agent's arguments in it, is removed here.
  // The helper was read when it started, so it goes too.
  await exec(a, sbx.id, `rm -f ${shq(staged)}${helper ? ` ${shq(helper)}` : ''}`, AbortSignal.timeout(STOP_GRACE_MS)).catch(
    () => undefined,
  )
  // Let a periodic sync that is mid-flight finish, but not for long: the
  // agent's exit status should not wait on a slow server.
  const waitUntil = Date.now() + FINAL_SYNC_WAIT_MS
  while (syncing && Date.now() < waitUntil) await new Promise((r) => setTimeout(r, 100))
  const overran = syncing
  if (overran) {
    // Cancelled, not left behind: it would keep this process alive and
    // could still apply changes after we reported skipping them. What it
    // already applied is recorded, within a short bound.
    syncCancel.abort()
    const settleBy = Date.now() + 2 * STOP_GRACE_MS
    while (syncing && Date.now() < settleBy) await new Promise((r) => setTimeout(r, 50))
  }
  if (result.detached) {
    log(`temps run: detached; the agent keeps running in ${sbx.id} (tab ${tab}).`)
  } else if (overran) {
    log(
      `temps run: a sync of ${sbx.id} did not finish within ${FINAL_SYNC_WAIT_MS / 1000}s and was cancelled; ` +
        'skipping the final one. Run `temps sandbox pull` later.',
    )
  } else if (!result.launched) {
    // The agent never ran, so nothing it did needs bringing back; changes an
    // earlier run left (say with --no-pull) stay in the sandbox until a
    // deliberate `temps sandbox pull`.
    if (managed && ws.isGit && opts.pull !== false) {
      log(`temps run: the agent never started in ${sbx.id}; nothing was synced.`)
    }
  } else if (managed && ws.isGit && opts.pull !== false) {
    // After a lost connection too: what the agent changed so far comes back,
    // and a later pull picks up the rest.
    await pull(a, sbx, ws, { automatic: true }).catch((e: Error) => log(`temps run: sync failed: ${e.message}`))
  }
  // Output still queued for a reader that takes none keeps the process
  // alive for good. A slow one (a pager) gets time, as long as it progresses.
  if (outputPending && !(await outputPending(outputLimits.abandonMs))) {
    if (sessionError) log(`temps run: ${sessionError.message}`)
    log('temps run: the reader of the output stopped reading; leaving without delivering the rest.')
    // Never a success: the reader has only part of the output.
    process.exitCode = sessionError ? 1 : result.code || 1
    processControl.exit(process.exitCode)
    return
  }
  if (sessionError) throw sessionError
  process.exitCode = result.code
}

export async function pullAction(opts: { sandbox?: string; markSynced?: boolean }): Promise<void> {
  surviveClosedReaders()
  const a = await api()
  const ws = identifyWorkspace(process.cwd(), a.baseUrl)
  if (!ws.isGit) throw new Error('temps sandbox pull needs a git checkout')
  const state = readState()
  let id = state[ws.key]?.sandboxId
  if (opts.sandbox) {
    // The sandbox holds work for the directory and revision that created
    // it; applying it anywhere else would put that work on the wrong branch.
    const problem = explicitSandboxMismatch(state, opts.sandbox, ws)
    if (problem) throw new Error(problem)
    id = opts.sandbox
  }
  const implicit = !opts.sandbox
  if (!id) throw new Error('No sandbox is linked to this directory; run `temps run <agent>` first or pass --sandbox')
  const sbx = await getSandbox(a, id)
  if (!sbx) throw new Error(`Sandbox ${id} not found`)
  if (opts.markSynced) {
    await markSynced(a, sbx, ws, implicit)
    return
  }
  if (!(await pull(a, sbx, ws, { implicit }))) process.exitCode = 1
}

/**
 * Record everything in the sandbox now as synced, applying nothing: the way
 * out of a conflict the user resolved by hand. Changes the sandbox holds that
 * are not in the checkout are not brought back after this.
 */
async function markSynced(a: Api, sbx: SandboxInfo, ws: WorkspaceIdentity, implicit: boolean): Promise<void> {
  let marked: string | null = null
  await withFileLock(pullLockFile(ws.key), async () => {
    // Checked again now that we hold the lock (we may have waited for a
    // sync): only the checkout this sandbox works for can hold the
    // resolution being recorded.
    const moved = branchMismatch(ws, sbx.id)
    if (moved) throw new Error(`${moved.replace(/ Switch back and run .*$/, '')} Switch back and run \`temps sandbox pull --mark-synced\` there.`)
    if (implicit) requireStillLinked(ws, sbx.id)
    const pending = pendingSyncFile(sbx.id)
    const rec = applyingFiles(pending)
    // After an interrupted apply the user reconciled that patch only: the
    // sync point moves to its tree, not past changes made since, which then
    // sync as usual.
    const interrupted = existsSync(rec.tree) ? readFileSync(rec.tree, 'utf8').trim() : null
    const script = interrupted
      ? advanceScript(sbx.cwd, interrupted)
      : baselineScript(sbx.cwd, { requireGit: true })
    const res = await exec(a, sbx.id, script)
    if (res.exit_code !== 0) {
      throw new Error(`Could not record the sync point in ${sbx.id} (exit ${res.exit_code}): ${res.stderr.trim()}`)
    }
    rmSync(pending, { force: true })
    rmSync(conflictPatchFile(pending), { force: true })
    rmSync(rec.tree, { force: true })
    rmSync(rec.patch, { force: true })
    marked = interrupted
  })
  log(
    marked
      ? `temps run: recorded the interrupted sync of ${sbx.id} as applied; changes made there since sync as usual.`
      : `temps run: recorded ${sbx.id}'s current state as synced; later changes there sync as usual.`,
  )
}

const collect = (val: string, prev: string[] = []) => [...prev, val]

export function registerRunCommand(program: Command): void {
  program
    .command('run')
    .description('Run a coding agent (claude, codex, …) in this directory\'s sandbox as if it were local')
    .argument('<agent>', 'Agent to run: claude, codex, opencode, or any binary in the sandbox image')
    .argument('[args...]', 'Arguments passed to the agent unchanged')
    .option('--sandbox <id>', 'Use this sandbox instead of the one linked to this directory')
    .option('--new', 'Create a fresh sandbox for this directory')
    .option('--no-upload', 'Do not upload the working tree when creating the sandbox')
    .option('--no-bypass', "Keep the agent's own approval prompts (also kept when its arguments choose an approval mode)")
    .option('--no-pull', "Do not apply the sandbox's changes locally when the agent exits")
    .option('-e, --env <NAME[=VALUE]>', 'Extra variable for the agent (repeatable)', collect)
    .option('--image <image>', 'Image for a new sandbox')
    .option('--backend <backend>', 'Backend for a new sandbox')
    .option('--tab <tab>', 'Terminal tab id (reattaches if it is still running)')
    .option('--workspace <dir>', 'Local directory to run in (default: the current directory)')
    .option('--sync-every <seconds>', "Also apply the sandbox's changes locally every N seconds while the agent runs")
    .option('--no-path-map', 'In piped mode, do not translate between local and sandbox paths')
    .option('--allow-plaintext', "Send the agent's credentials even over a plain http:// API URL to another host")
    .allowUnknownOption()
    .addHelpText(
      'after',
      '\nPut `--` before the agent when its arguments include flags, so they reach\n' +
        'the agent untouched:\n' +
        '  temps run claude -- -p "fix the tests" --output-format stream-json\n' +
        '  temps run -- claude --continue\n' +
        '\nEach run keeps one terminal open on the server for as long as the agent runs,\n' +
        'and the server allows 4 open terminals per user: a fifth agent is refused\n' +
        'until one of them ends.\n',
    )
    .action(async (agent: string, args: string[], opts: RunOptions) => {
      await runAction(agent, args, opts)
    })
}
