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

import { realpathSync } from 'node:fs'
import { basename, relative, resolve } from 'node:path'
import type { Command } from 'commander'

import { credentials, config, requireAuth } from '../../config/store.js'
import { normalizeApiUrl } from '../../lib/api-client.js'
import { readApiError, sandboxUrl } from '../sandbox/index.js'
import { agentArgs, agentSpec, missingCredentialWarning, sessionEnv } from './agents.js'
import { CREATE_TIMEOUT_MS, DEFAULT_REQUEST_TIMEOUT_MS, fetchWithDeadline, TRANSFER_TIMEOUT_MS } from './deadline.js'
import { PathRewriter, RewriteChain } from './path-map.js'
import { PIPE_HELPER, PIPE_HELPER_PATH } from './pipe.js'
import { runAgentSession, STOP_GRACE_MS } from './session.js'
import {
  advanceScript,
  applyPatch,
  baselineScript,
  branchMismatch,
  buildRemoteCommand,
  buildUploadBundle,
  chunk,
  identifyWorkspace,
  LockTimeoutError,
  newTabId,
  parsePullOutput,
  pidFile,
  pullScript,
  READY_MARKER,
  readState,
  remoteDir,
  shq,
  assemblePatch,
  pullCleanupScript,
  pullLockFile,
  pullOutDir,
  updateState,
  withFileLock,
  workspaceLockFile,
  type WorkspaceIdentity,
} from './workspace.js'

interface Api {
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
}

const log = (msg: string) => process.stderr.write(`${msg}\n`)

/** How long the end of a run waits for an in-flight periodic sync. */
const FINAL_SYNC_WAIT_MS = 60_000

async function api(): Promise<Api> {
  await requireAuth()
  const apiKey = await credentials.getApiKey()
  if (!apiKey) throw new Error('Not authenticated. Run `temps login` first.')
  return { baseUrl: normalizeApiUrl(config.get('apiUrl')), apiKey }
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

async function readFile(a: Api, id: string, path: string): Promise<Buffer> {
  // api-coverage: GET /v1/sandboxes/{id}/fs/read
  const res = await request<{ contents_b64: string }>(
    a,
    `/${encodeURIComponent(id)}/fs/read?path=${encodeURIComponent(path)}`,
    {},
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
async function upload(a: Api, sbx: SandboxInfo, ws: WorkspaceIdentity): Promise<void> {
  const started = Date.now()
  const bundle = buildUploadBundle(ws)
  // Under the sandbox user's home: `/fs/write` gives files there to that
  // user, while elsewhere they belong to root and `exec` (which runs as the
  // sandbox user) could not read them back.
  const staging = '/home/temps/.cache/temps-run/upload'
  const sizes: string[] = []
  const pieces: Array<[string, Buffer]> = []
  chunk(bundle.tree).forEach((part, i) => pieces.push([`${staging}/tree.${String(i).padStart(4, '0')}`, part]))
  sizes.push(`${(bundle.tree.length / 1024 / 1024).toFixed(1)} MiB of files`)
  if (bundle.gitDir) {
    chunk(bundle.gitDir).forEach((part, i) => pieces.push([`${staging}/git.${String(i).padStart(4, '0')}`, part]))
    sizes.push(`${(bundle.gitDir.length / 1024 / 1024).toFixed(1)} MiB of git history`)
  }
  log(`temps run: uploading ${sizes.join(' and ')}…`)
  for (const [path, part] of pieces) await writeFile(a, sbx.id, path, part)

  const wd = sbx.cwd
  const script = [
    'set -e',
    `mkdir -p ${shq(wd)}`,
    // -P: GNU tar otherwise writes a mode-000 placeholder for each symlink
    // whose target contains `..` and swaps the link in at the end, which
    // fails on some bind mounts. The archive is ours, built from
    // `git ls-files`, so member names are relative and never contain `..`.
    `cat ${staging}/tree.* | tar -xzPf - -C ${shq(wd)}`,
    bundle.gitDir
      ? `cat ${staging}/git.* | tar -xzPf - -C ${shq(wd)} && git -C ${shq(wd)} reset -q`
      : 'true',
    `rm -rf ${staging}`,
    baselineScript(wd),
  ].join('\n')
  const res = await exec(a, sbx.id, script)
  if (res.exit_code !== 0) {
    throw new Error(`Unpacking the workspace in ${sbx.id} failed (exit ${res.exit_code}): ${res.stderr.trim()}`)
  }
  log(`temps run: workspace ready in ${((Date.now() - started) / 1000).toFixed(1)}s`)
}

/** Find this directory's sandbox, or create and seed one. */
async function resolveSandbox(
  a: Api,
  ws: WorkspaceIdentity,
  opts: RunOptions,
): Promise<{ sbx: SandboxInfo; managed: boolean }> {
  if (opts.sandbox) {
    const sbx = await getSandbox(a, opts.sandbox)
    if (!sbx) throw new Error(`Sandbox ${opts.sandbox} not found`)
    return { sbx, managed: false }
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
): Promise<{ sbx: SandboxInfo; managed: boolean }> {
  const known = readState()[ws.key]
  if (known && !opts.new) {
    const sbx = await getSandbox(a, known.sandboxId)
    if (sbx && sbx.status !== 'destroyed' && sbx.status !== 'failed') return { sbx, managed: true }
    log(`temps run: sandbox ${known.sandboxId} for this directory is gone; creating a new one`)
  }

  log(`temps run: creating a sandbox for ${ws.root}${ws.branch ? ` (${ws.branch})` : ''}…`)
  const body: Record<string, unknown> = { lifecycle: 'workspace', name: sandboxName(ws) }
  if (opts.image) body.image = opts.image
  if (opts.backend) body.backend = opts.backend
  const created = await request<{ sandbox: SandboxInfo }>(
    a,
    '',
    { method: 'POST', body: JSON.stringify(body) },
    CREATE_TIMEOUT_MS,
  )
  if (!created) throw new Error('Creating the sandbox returned 404; is this server new enough?')
  const sbx = created.sandbox
  if (opts.upload !== false) {
    try {
      await upload(a, sbx, ws)
    } catch (err) {
      // The directory is not linked to it yet, so nothing would ever reuse
      // or remove it: remove it now and let the next run start clean.
      // Same call as `temps sandbox rm`.
      const removed = await request(a, `/${encodeURIComponent(sbx.id)}/stop`, { method: 'POST' }).then(
        () => true,
        () => false,
      )
      const tail = removed
        ? `Removed the new sandbox ${sbx.id}.`
        : `Could not remove the new sandbox ${sbx.id}; remove it with \`temps sandbox rm ${sbx.id}\`.`
      throw new Error(`${(err as Error).message}\n${tail}`)
    }
  }
  // Linked only once it is ready to use.
  await updateState((state) => {
    state[ws.key] = {
      sandboxId: sbx.id,
      root: ws.root,
      branch: ws.branch,
      apiUrl: a.baseUrl,
      createdAt: new Date().toISOString(),
    }
  })
  return { sbx, managed: true }
}

/**
 * Apply the sandbox's changes to the local checkout. One sync per workspace
 * at a time across processes (see `pullLockFile`); a periodic sync that
 * finds another one running skips this round instead of queueing.
 */
async function pull(a: Api, sbx: SandboxInfo, ws: WorkspaceIdentity, quiet = false): Promise<boolean> {
  try {
    return await withFileLock(pullLockFile(ws.key), () => pullLocked(a, sbx, ws, quiet), {
      timeoutMs: quiet ? 0 : 10 * 60 * 1000,
      onWait: quiet ? undefined : () => log('temps run: waiting for another sync of this workspace to finish…'),
    })
  } catch (e) {
    if (quiet && e instanceof LockTimeoutError) return false
    throw e
  }
}

async function pullLocked(a: Api, sbx: SandboxInfo, ws: WorkspaceIdentity, quiet: boolean): Promise<boolean> {
  const outDir = pullOutDir()
  try {
    const res = await exec(a, sbx.id, pullScript(sbx.cwd, outDir))
    if (res.exit_code !== 0) {
      log(`temps run: could not read changes from ${sbx.id}: ${res.stderr.trim()}`)
      return false
    }
    const header = parsePullOutput(res.stdout)
    const pieces: Buffer[] = []
    for (const part of header.parts) pieces.push(await readFile(a, sbx.id, `${outDir}/${part}`))
    const patch = assemblePatch(header, pieces)
    // The sandbox holds work for one branch. If the checkout moved to another
    // one meanwhile, applying would put that work on the wrong branch, and
    // recording the sync point would lose it for the right one.
    const moved = branchMismatch(ws, sbx.id)
    if (moved) {
      if (patch.length > 0) log(`temps run: not applying the sandbox's changes: ${moved}`)
      return false
    }
    const applied = applyPatch(ws.root, patch)
    if (!quiet || patch.length > 0) log(`temps run: ${applied.message}`)
    if (applied.ok && patch.length > 0) {
      const adv = await exec(a, sbx.id, advanceScript(sbx.cwd, header.tree))
      if (adv.exit_code !== 0) log(`temps run: could not record the sync point: ${adv.stderr.trim()}`)
    }
    return applied.ok
  } finally {
    await exec(a, sbx.id, pullCleanupScript(outDir)).catch(() => undefined)
  }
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

/** Local → sandbox mapping for every spelling of the root, longest first. */
function inboundPaths(gitRoot: string, logical: string, remote: string): RewriteChain {
  const roots = [...new Set([gitRoot, logical, real(gitRoot)])].sort((x, y) => y.length - x.length)
  return new RewriteChain(roots.map((root) => new PathRewriter(root, remote)))
}

export async function runAction(agent: string, args: string[], opts: RunOptions): Promise<void> {
  const a = await api()
  // A launcher may start us from its own directory and name the workspace
  // explicitly (Paseo's daemon starts Codex's app-server that way).
  const cwd = opts.workspace ? resolve(opts.workspace) : process.cwd()
  const ws = identifyWorkspace(cwd, a.baseUrl)
  // Launchers pass the agent as an absolute path on *their* host
  // (`/usr/local/bin/codex`); inside the sandbox only the name matters.
  const spec = agentSpec(agent.includes('/') ? basename(agent) : agent)
  const env = sessionEnv(spec, opts.env ?? [], process.env)
  const warning = missingCredentialWarning(agent, spec, env)
  if (warning) log(`temps run: ${warning}`)

  const { sbx, managed } = await resolveSandbox(a, ws, opts)
  const tab = opts.tab ?? newTabId()
  const tty = process.stdin.isTTY === true && process.stdout.isTTY === true
  const mapPaths = !tty && opts.pathMap !== false && ws.root !== sbx.cwd
  const syncSecs = opts.syncEvery ? Number(opts.syncEvery) : 0
  if (opts.syncEvery && !(syncSecs >= 2)) throw new Error('--sync-every must be at least 2 seconds')
  let syncing = false
  const syncTimer =
    managed && ws.isGit && syncSecs > 0
      ? setInterval(() => {
          if (syncing) return
          syncing = true
          void pull(a, sbx, ws, true)
            .catch((e: Error) => log(`temps run: sync failed: ${e.message}`))
            .finally(() => {
              syncing = false
            })
        }, syncSecs * 1000)
      : null
  const cmd = buildRemoteCommand({
    dir: remoteDir(sbx.cwd, ws.root, real(cwd)),
    binary: spec.binary,
    args: agentArgs(spec, args, opts.bypass !== false),
    tty,
    tab,
  })

  // The pipe helper is written on every piped run, so a sandbox always has
  // the version this CLI speaks.
  if (!tty) await writeFile(a, sbx.id, PIPE_HELPER_PATH, Buffer.from(PIPE_HELPER))

  const result = await runAgentSession({
    baseUrl: a.baseUrl,
    apiKey: a.apiKey,
    sandboxId: sbx.id,
    tab,
    cmd,
    env,
    log,
    readyMarker: tty ? undefined : READY_MARKER,
    mapIn: mapPaths ? inboundPaths(ws.root, logicalRoot(cwd, ws.root), sbx.cwd) : undefined,
    mapOut: mapPaths ? new PathRewriter(sbx.cwd, logicalRoot(cwd, ws.root)) : undefined,
    mapErr: mapPaths ? new PathRewriter(sbx.cwd, logicalRoot(cwd, ws.root)) : undefined,
    stopRemote: async () => {
      await exec(
        a,
        sbx.id,
        `p=$(cat ${shq(pidFile(tab))} 2>/dev/null) && kill -TERM "$p" 2>/dev/null; true`,
        AbortSignal.timeout(STOP_GRACE_MS),
      ).catch(() => undefined)
    },
  })

  if (syncTimer) clearInterval(syncTimer)
  // Let a periodic sync that is mid-flight finish, but not for long: the
  // agent's exit status should not wait on a slow server.
  const waitUntil = Date.now() + FINAL_SYNC_WAIT_MS
  while (syncing && Date.now() < waitUntil) await new Promise((r) => setTimeout(r, 100))
  if (result.detached) {
    log(`temps run: detached; the agent keeps running in ${sbx.id} (tab ${tab}).`)
  } else if (syncing) {
    log(`temps run: a sync of ${sbx.id} is still running; skipping the final one. Run \`temps sandbox pull\` later.`)
  } else if (managed && ws.isGit && opts.pull !== false) {
    // After a lost connection too: what the agent changed so far comes back,
    // and a later pull picks up the rest.
    await pull(a, sbx, ws).catch((e: Error) => log(`temps run: sync failed: ${e.message}`))
  }
  process.exitCode = result.code
}

export async function pullAction(opts: { sandbox?: string }): Promise<void> {
  const a = await api()
  const ws = identifyWorkspace(process.cwd(), a.baseUrl)
  if (!ws.isGit) throw new Error('temps sandbox pull needs a git checkout')
  const id = opts.sandbox ?? readState()[ws.key]?.sandboxId
  if (!id) throw new Error('No sandbox is linked to this directory; run `temps run <agent>` first or pass --sandbox')
  const sbx = await getSandbox(a, id)
  if (!sbx) throw new Error(`Sandbox ${id} not found`)
  if (!(await pull(a, sbx, ws))) process.exitCode = 1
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
    .option('--no-bypass', "Keep the agent's own approval prompts")
    .option('--no-pull', "Do not apply the sandbox's changes locally when the agent exits")
    .option('-e, --env <NAME[=VALUE]>', 'Extra variable for the agent (repeatable)', collect)
    .option('--image <image>', 'Image for a new sandbox')
    .option('--backend <backend>', 'Backend for a new sandbox')
    .option('--tab <tab>', 'Terminal tab id (reattaches if it is still running)')
    .option('--workspace <dir>', 'Local directory to run in (default: the current directory)')
    .option('--sync-every <seconds>', "Also apply the sandbox's changes locally every N seconds while the agent runs")
    .option('--no-path-map', 'In piped mode, do not translate between local and sandbox paths')
    .allowUnknownOption()
    .addHelpText(
      'after',
      '\nPut `--` before the agent when its arguments include flags, so they reach\n' +
        'the agent untouched:\n' +
        '  temps run claude -- -p "fix the tests" --output-format stream-json\n' +
        '  temps run -- claude --continue\n',
    )
    .action(async (agent: string, args: string[], opts: RunOptions) => {
      await runAction(agent, args, opts)
    })
}
