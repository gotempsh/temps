// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Which sandbox a directory runs in, and how its files get there and back.
 *
 * A directory maps to one persistent (`workspace` lifecycle) sandbox, keyed
 * by the git root and branch (or the plain path outside git). Reusing it is
 * what lets `claude --continue`/`--resume` find the earlier session, since
 * Claude Code keys sessions by working directory and keeps them in the
 * sandbox's home volume.
 *
 * Files go in once, when the sandbox is created: the working tree as it is
 * on disk (tracked and untracked files, `.gitignore` respected, uncommitted
 * changes included) plus a one-commit clone of the repository so `git
 * status`, `git diff` and `git log -1` work inside. Re-uploading on every run
 * would overwrite what the agent did, so later runs reuse the sandbox's copy.
 *
 * Changes come back with `pull`: the sandbox diffs its working tree against
 * the tree recorded at upload (or at the last pull) and the patch is applied
 * locally with `git apply`.
 */

import { execFileSync, spawnSync } from 'node:child_process'
import { createHash, type Hash, randomBytes } from 'node:crypto'
import {
  closeSync,
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  readSync,
  renameSync,
  rmSync,
  statSync,
  utimesSync,
  writeFileSync,
  writeSync,
} from 'node:fs'
import { tmpdir, homedir } from 'node:os'
import { dirname, join, relative, resolve, sep, posix } from 'node:path'

import { PIPE_HELPER_PATH } from './pipe.js'

/**
 * Why changes for `ws` must not be applied to its checkout now, or null if
 * they can be: the checkout has moved to another branch since the sandbox
 * was set up for it, and applying there would put the work on the wrong
 * branch.
 */
export function branchMismatch(ws: WorkspaceIdentity, sandboxId: string): string | null {
  if (!ws.isGit) return null
  const now = checkoutState(ws.root)
  if (now.branch === ws.branch && now.detachedAt === ws.detachedAt) return null
  const name = (s: { branch: string | null; detachedAt: string | null }) =>
    s.branch ? `branch ${s.branch}` : s.detachedAt ? `a detached HEAD at ${s.detachedAt.slice(0, 12)}` : 'a detached HEAD'
  return (
    `${ws.root} is now on ${name(now)}, and sandbox ${sandboxId} holds work for ${name(ws)}. ` +
    `Switch back and run \`temps sandbox pull --sandbox ${sandboxId}\`.`
  )
}

/**
 * Why `sandboxId`'s changes must not be applied to the checkout `ws`, or
 * null when they may: the sandbox is linked to this very directory and
 * revision. A sandbox linked nowhere (created with `--no-upload`, or by
 * another machine) has no sync point to pull from.
 */
export function explicitSandboxMismatch(
  state: Record<string, WorkspaceRecord>,
  sandboxId: string,
  ws: WorkspaceIdentity,
): string | null {
  const entry = Object.entries(state).find(
    ([, r]) => r.sandboxId === sandboxId || (Array.isArray(r.previous) && r.previous.includes(sandboxId)),
  )
  if (!entry) {
    return (
      `Sandbox ${sandboxId} is not linked to a directory on this machine, so there is nothing to sync from it. ` +
      'Only a sandbox `temps run` created and uploaded a checkout to can be pulled.'
    )
  }
  const [key, rec] = entry
  if (key === ws.key) return null
  const revision = rec.branch ? `branch ${rec.branch}` : 'a detached HEAD'
  return (
    `Sandbox ${sandboxId} holds work for ${rec.root} on ${revision}, not for this checkout ` +
    `(${ws.root}${ws.branch ? ` on branch ${ws.branch}` : ''}). Switch to it there and run the pull again.`
  )
}

/** Where the CLI remembers which sandbox serves which directory. */
export function stateFile(): string {
  return join(process.env.HOME || homedir(), '.temps', 'run-sandboxes.json')
}

export interface WorkspaceIdentity {
  /** Absolute local root (git toplevel, or the directory itself). */
  root: string
  /** Current branch, or null outside git / on a detached HEAD. */
  branch: string | null
  /** On a detached HEAD, the commit it points at (null otherwise). */
  detachedAt: string | null
  isGit: boolean
  /** Stable id for (api, root, branch). */
  key: string
}

export interface WorkspaceRecord {
  sandboxId: string
  root: string
  branch: string | null
  apiUrl: string
  createdAt: string
  /**
   * Sandboxes this one replaced (`--new`), newest first, so their work can
   * still be pulled explicitly into the same checkout and revision.
   */
  previous?: string[]
}

/** How many replaced sandboxes a record remembers. */
export const MAX_PREVIOUS_SANDBOXES = 20

/** `rec` pointing at `sandboxId`, remembering the sandbox it replaces. */
export function linkSandbox(
  old: WorkspaceRecord | undefined,
  rec: Omit<WorkspaceRecord, 'previous'>,
): WorkspaceRecord {
  const previous = old?.previous ?? []
  const replaced = old && old.sandboxId !== rec.sandboxId ? [old.sandboxId] : []
  const list = [...replaced, ...previous.filter((id) => id !== rec.sandboxId)].slice(0, MAX_PREVIOUS_SANDBOXES)
  return list.length > 0 ? { ...rec, previous: list } : { ...rec }
}

function git(cwd: string, args: string[]): string | null {
  const res = spawnSync('git', args, { cwd, encoding: 'utf8' })
  if (res.status !== 0) return null
  return res.stdout.trim()
}

export function workspaceKey(apiUrl: string, root: string, branch: string | null): string {
  return createHash('sha256')
    .update(`${apiUrl}\0${root}\0${branch ?? ''}`)
    .digest('hex')
    .slice(0, 16)
}

/** Which revision a checkout is on: its branch, or the commit of a detached HEAD. */
function checkoutState(root: string): { branch: string | null; detachedAt: string | null } {
  const branch = git(root, ['symbolic-ref', '--quiet', '--short', 'HEAD'])
  return { branch, detachedAt: branch ? null : git(root, ['rev-parse', '-q', '--verify', 'HEAD']) }
}

/** The nearest `.git` at or above `dir`, or null. */
function gitMarkerAbove(dir: string): string | null {
  for (let d = resolve(dir); ; d = dirname(d)) {
    if (existsSync(join(d, '.git'))) return join(d, '.git')
    if (dirname(d) === d) return null
  }
}

/**
 * The repository root containing `cwd`, or null when `cwd` is not in one.
 * Outside means git found no repository and there is no `.git` above
 * either: when git fails on a directory that has one (git not installed,
 * dubious ownership, a corrupt HEAD) it is still a checkout, and treating
 * it as a plain directory would upload all of it, `.git` and ignored files
 * included.
 */
export function gitToplevel(cwd: string): string | null {
  const res = spawnSync('git', ['rev-parse', '--show-toplevel'], { cwd, encoding: 'utf8' })
  if (res.status === 0) return res.stdout.trim()
  const marker = gitMarkerAbove(cwd)
  if (!marker) return null
  const why = res.error
    ? `git could not run (${res.error.message})`
    : (res.stderr ?? '').trim() || `git exited ${res.status}`
  throw new Error(
    `Could not read the git checkout at ${dirname(marker)}: ${why}. Fix it and try again; ` +
      'uploading it as a plain directory would include .git and ignored files.',
  )
}

export function identifyWorkspace(cwd: string, apiUrl: string): WorkspaceIdentity {
  const top = gitToplevel(cwd)
  if (!top) {
    return { root: cwd, branch: null, detachedAt: null, isGit: false, key: workspaceKey(apiUrl, cwd, null) }
  }
  const { branch, detachedAt } = checkoutState(top)
  // Every detached checkout has no branch; the commit tells them apart.
  const revision = branch ?? (detachedAt ? `@${detachedAt}` : null)
  return { root: top, branch, detachedAt, isGit: true, key: workspaceKey(apiUrl, top, revision) }
}

export function readState(file = stateFile()): Record<string, WorkspaceRecord> {
  if (!existsSync(file)) return {}
  try {
    const parsed: unknown = JSON.parse(readFileSync(file, 'utf8'))
    return parsed && typeof parsed === 'object' ? (parsed as Record<string, WorkspaceRecord>) : {}
  } catch {
    return {}
  }
}

/** Replace the state file atomically (write a sibling, then rename over it). */
export function writeState(state: Record<string, WorkspaceRecord>, file = stateFile()): void {
  mkdirSync(dirname(file), { recursive: true, mode: 0o700 })
  const tmp = `${file}.${process.pid}.${randomBytes(4).toString('hex')}.tmp`
  writeFileSync(tmp, `${JSON.stringify(state, null, 2)}\n`, { mode: 0o600 })
  renameSync(tmp, file)
}

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch (e) {
    return (e as NodeJS.ErrnoException).code === 'EPERM'
  }
}

/** A lock file stayed held past the timeout. */
export class LockTimeoutError extends Error {
  constructor(readonly lock: string) {
    super(`Timed out waiting for ${lock}; if no other temps run is active, delete that file and retry.`)
    this.name = 'LockTimeoutError'
  }
}

export interface LockOptions {
  /** Give up after this long. */
  timeoutMs?: number
  /** A lock older than this is taken over even if its owner looks alive. */
  staleMs?: number
  /** Called once if the lock is busy, to say what we are waiting for. */
  onWait?: () => void
}

/** How often a held lock's mtime is refreshed, so a long hold never looks stale by age. */
const LOCK_HEARTBEAT_MS = 30_000

/** A takeover guard older than this was left by a process that died mid-takeover. */
const TAKEOVER_GUARD_STALE_MS = 10_000

/**
 * Remove a stale lock, but only if it is still the one we judged stale
 * (`seen` is its content then). Takeovers are serialised by a guard file
 * (`<lock>.takeover`, `O_EXCL`), and the lock is removed only while holding
 * it and only if it still holds `seen`: a process that judged the same lock
 * stale but lost the race finds a different owner's token and leaves that
 * lock alone. Nothing is ever moved aside, so the lock path is never empty
 * while someone owns it. Returns true when the stale lock is gone and the
 * caller may try to acquire it.
 */
export function takeOverStale(lock: string, seen: string): boolean {
  const guard = `${lock}.takeover`
  try {
    closeSync(openSync(guard, 'wx', 0o600))
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code !== 'EEXIST') throw e
    // Someone else is taking over; a guard that stays is a dead process's.
    try {
      if (Date.now() - statSync(guard).mtimeMs > TAKEOVER_GUARD_STALE_MS) rmSync(guard, { force: true })
    } catch {
      // gone meanwhile
    }
    return false
  }
  try {
    let current: string
    try {
      current = readFileSync(lock, 'utf8')
    } catch {
      return true // released meanwhile: free to acquire
    }
    if (current !== seen) return false
    rmSync(lock, { force: true })
    return true
  } finally {
    rmSync(guard, { force: true })
  }
}

/**
 * Run `fn` holding an exclusive lock file (`O_EXCL`, so it works across
 * processes). The file holds an owner token (`pid:random`): only the owner
 * removes it, and a lock whose owner has exited, or that has not been
 * refreshed for `staleMs` (holders refresh it every 30 s), is taken over
 * with {@link takeOverStale}, so a crashed run never wedges later ones.
 */
export async function withFileLock<T>(lock: string, fn: () => Promise<T> | T, opts: LockOptions = {}): Promise<T> {
  const timeoutMs = opts.timeoutMs ?? 30_000
  const staleMs = opts.staleMs ?? 10 * 60 * 1000
  const deadline = Date.now() + timeoutMs
  const token = `${process.pid}:${randomBytes(6).toString('hex')}`
  mkdirSync(dirname(lock), { recursive: true, mode: 0o700 })
  let warned = false
  for (;;) {
    try {
      const fd = openSync(lock, 'wx', 0o600)
      writeSync(fd, token)
      closeSync(fd)
      break
    } catch (e) {
      if ((e as NodeJS.ErrnoException).code !== 'EEXIST') throw e
    }
    let seen: string
    let stale = false
    try {
      seen = readFileSync(lock, 'utf8')
      const owner = Number(seen.split(':')[0])
      const age = Date.now() - statSync(lock).mtimeMs
      // An empty file is a lock being written right now, not a dead one.
      stale = age > staleMs || (Number.isInteger(owner) && owner > 0 && !pidAlive(owner))
    } catch (e) {
      // Released between our open and our read: try again at once. Anything
      // else (a directory, no permission) will not go away by retrying.
      if ((e as NodeJS.ErrnoException).code === 'ENOENT') continue
      throw new Error(`Could not read the lock file ${lock}: ${(e as Error).message}`)
    }
    if (stale && takeOverStale(lock, seen)) continue
    if (Date.now() >= deadline) {
      throw new LockTimeoutError(lock)
    }
    if (!warned) {
      warned = true
      opts.onWait?.()
    }
    await new Promise((r) => setTimeout(r, 100))
  }
  const ours = () => {
    try {
      return readFileSync(lock, 'utf8') === token
    } catch {
      return false
    }
  }
  const heartbeat = setInterval(() => {
    if (!ours()) return
    const now = new Date()
    try {
      utimesSync(lock, now, now)
    } catch {
      // removed meanwhile; nothing to refresh
    }
  }, LOCK_HEARTBEAT_MS)
  heartbeat.unref()
  try {
    return await fn()
  } finally {
    clearInterval(heartbeat)
    // Only our own: after a takeover the file belongs to someone else.
    if (ours()) rmSync(lock, { force: true })
  }
}

/**
 * Read-modify-write the state file under its lock, so two `temps run`s
 * starting at once (in different directories) never drop each other's
 * entries.
 */
export async function updateState(
  change: (state: Record<string, WorkspaceRecord>) => void,
  file = stateFile(),
): Promise<void> {
  await withFileLock(`${file}.lock`, () => {
    const state = readState(file)
    change(state)
    writeState(state, file)
  })
}

/** Held while a workspace's sandbox is looked up, created and seeded. */
export function workspaceLockFile(key: string, file = stateFile()): string {
  return join(dirname(file), 'run-locks', `${key}.lock`)
}

/**
 * Held across one whole sync (snapshot, apply, record), so two `temps run`s
 * or a `temps sandbox pull` on the same workspace never apply the same
 * changes twice or move the sync point backwards.
 */
export function pullLockFile(key: string, file = stateFile()): string {
  return join(dirname(file), 'run-locks', `${key}.pull.lock`)
}

/**
 * Where a sync point is kept when a patch was applied locally but could not
 * be recorded in the sandbox; the next sync records it before anything else.
 */
export function pendingSyncFile(sandboxId: string, file = stateFile()): string {
  return join(dirname(file), 'run-pending', `${sandboxId}.tree`)
}

/**
 * The directory inside the sandbox that corresponds to `cwd`: the sandbox's
 * work dir plus `cwd`'s path below the workspace root.
 */
export function remoteDir(workDir: string, root: string, cwd: string): string {
  const rel = relative(root, cwd)
  if (rel === '' || rel.startsWith('..')) return workDir
  return posix.join(workDir, ...rel.split(sep))
}

/** POSIX single-quote a word for `sh -c`. */
export function shq(word: string): string {
  return `'${word.replace(/'/g, `'\\''`)}'`
}

/** Where the remote program records its pid, so we can stop it later. */
export function pidFile(tab: string): string {
  return `/tmp/temps-run/${tab}.pid`
}

/**
 * Shell that stops the program a `temps run` tab started. `TERM` asks it to
 * exit. `KILL` ends it and everything it started (its process group, or its
 * direct children when it does not lead one, such as the agent under the
 * pipe helper), then prints `stopped` once it is gone or `running` if it is
 * still there after two seconds. Without a pid file nothing can be said.
 */
export function stopScript(tab: string, signal: 'TERM' | 'KILL'): string {
  const pid = shq(pidFile(tab))
  if (signal === 'TERM') return `p=$(cat ${pid} 2>/dev/null) || exit 0; kill -TERM "$p" 2>/dev/null; exit 0`
  return [
    `p=$(cat ${pid} 2>/dev/null) || { echo unknown; exit 0; }`,
    'kill -0 "$p" 2>/dev/null || { echo stopped; exit 0; }',
    'command -v pkill >/dev/null 2>&1 && pkill -KILL -P "$p" 2>/dev/null',
    // `kill -9 -PID` is the group form every sh takes; dash rejects `--`.
    'kill -9 -"$p" 2>/dev/null || kill -9 "$p" 2>/dev/null',
    'i=0',
    'while [ $i -lt 20 ]; do kill -0 "$p" 2>/dev/null || { echo stopped; exit 0; }; sleep 0.1; i=$((i+1)); done',
    'echo running',
  ].join('\n')
}

/** A fresh tab id for one `temps run` invocation. */
export function newTabId(): string {
  return `run-${randomBytes(5).toString('hex')}`
}

/**
 * Printed by the remote command (piped mode only) once its PTY is raw and
 * the pipe helper is about to start. The CLI holds stdin until it sees this,
 * so nothing typed ahead is echoed back, and treats everything after it as
 * frames. An OSC sequence, so even a terminal that saw it would ignore it.
 */
export const READY_MARKER = '\u001b]777;temps-run-ready\u0007'

/**
 * The shell command the sandbox runs for one agent invocation.
 *
 * - Records its pid first, so the CLI can stop the agent when the caller
 *   kills `temps run` (an ADE closing a pane) instead of leaving it running.
 *   In piped mode that pid becomes the pipe helper's, which passes the
 *   signal on.
 * - Without a local TTY the agent runs under the pipe helper (see
 *   `pipe.ts`): real pipes for stdin, stdout and stderr, framed over a
 *   raw-mode PTY, so stdout stays machine-readable and stdin can end.
 * - Runs through a login `bash` when there is one, because that is where
 *   the images put the agent CLIs on `PATH`.
 */
export function buildRemoteCommand(opts: {
  dir: string
  binary: string
  args: string[]
  tty: boolean
  tab: string
  /** Where the pipe helper was written (tests run it from elsewhere). */
  helper?: string
}): string {
  const argv = [opts.binary, ...opts.args].map(shq).join(' ')
  const pid = pidFile(opts.tab)
  const runner = opts.tty ? 'exec' : `exec perl ${shq(opts.helper ?? PIPE_HELPER_PATH)}`
  return [
    `mkdir -p /tmp/temps-run && echo $$ > ${shq(pid)}; `,
    `cd ${shq(opts.dir)} || exit 127; `,
    opts.tty
      ? ''
      : 'command -v perl >/dev/null 2>&1 || { echo "temps run: piped mode needs perl in the sandbox image" >&2; exit 127; }; ' +
        `stty raw -echo 2>/dev/null; printf '\\033]777;temps-run-ready\\007'; `,
    `if command -v bash >/dev/null 2>&1; then ${runner} bash -lc 'exec "$@"' temps-run ${argv}; `,
    `else ${runner} ${argv}; fi`,
  ].join('')
}

/** Files to upload: tracked plus untracked-but-not-ignored, NUL separated. */
function listFiles(root: string, isGit: boolean): Buffer | null {
  if (!isGit) return null
  return execFileSync('git', ['ls-files', '-z', '--cached', '--others', '--exclude-standard'], {
    cwd: root,
    maxBuffer: 256 * 1024 * 1024,
  })
}

/**
 * `url` without credentials, so the sandbox's `.git/config` never keeps a
 * token from the local origin (`https://user:token@host/repo`). For http(s)
 * the user name goes too, since it is often the token itself; for other
 * schemes (`ssh://git@host/repo`) only a password is removed. scp-style
 * remotes (`git@host:repo`) carry no secret and are kept. Returns null when
 * the URL looks like it holds credentials but cannot be parsed, so the
 * caller leaves the remote out rather than copy them.
 */
export function sanitizeRemoteUrl(url: string): string | null {
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(url)) return url
  let u: URL
  try {
    u = new URL(url)
  } catch {
    const authority = url.replace(/^[^:]+:\/\//, '').split('/')[0] ?? ''
    return authority.includes('@') ? null : url
  }
  const http = u.protocol === 'http:' || u.protocol === 'https:'
  if (!u.password && !(http && u.username)) return url
  u.password = ''
  if (http) u.username = ''
  return u.toString()
}

/** Whether a directory entry exists, without following a symlink. */
export function entryExists(path: string): boolean {
  try {
    lstatSync(path)
    return true
  } catch {
    return false
  }
}

/** Inside the uploaded `.git`: the paths {@link stageForcedScript} stages. */
const FORCED_LIST = 'temps-run-forced'

/** Ignored files the index tracks but HEAD does not (new and `git add -f`), that exist. */
function forcedFiles(root: string): string[] {
  const listed = execFileSync('git', ['ls-files', '-z', '--cached', '--ignored', '--exclude-standard'], {
    cwd: root,
    maxBuffer: 256 * 1024 * 1024,
  })
    .toString('utf8')
    .split('\0')
    .filter((p) => p !== '')
  if (listed.length === 0) return []
  const head = spawnSync('git', ['ls-tree', '-r', '-z', '--name-only', 'HEAD'], {
    cwd: root,
    maxBuffer: 256 * 1024 * 1024,
  })
  const inHead = new Set(head.status === 0 ? head.stdout.toString('utf8').split('\0') : [])
  return listed.filter((p) => !inHead.has(p) && entryExists(join(root, p)))
}

/**
 * Shell, run in the unpacked checkout after `git reset`, that stages again
 * the ignored files the local index had (see `forcedFiles`).
 */
export function stageForcedScript(dir: string): string {
  const d = shq(dir)
  return [
    `if [ -s ${d}/.git/${FORCED_LIST} ]; then`,
    `  (cd ${d} && git add -f --pathspec-from-file=.git/${FORCED_LIST} --pathspec-file-nul) || exit 7`,
    'fi',
    `rm -f ${d}/.git/${FORCED_LIST}`,
  ].join('\n')
}

export interface UploadBundle {
  /** Gzipped tar of the working tree (a file in a private temp dir). */
  tree: string
  /** Gzipped tar of a one-commit `.git`, or null outside git. */
  gitDir: string | null
  /** Remove the temp dir. */
  dispose(): void
}

/**
 * Build the tarballs `upload` sends, as files: a big repository never has to
 * fit in memory, and `upload` reads them back one piece at a time.
 */
export function buildUploadBundle(id: WorkspaceIdentity): UploadBundle {
  const scratch = mkdtempSync(join(tmpdir(), 'temps-run-'))
  const dispose = () => rmSync(scratch, { recursive: true, force: true })
  try {
    const tree = join(scratch, 'tree.tgz')
    const files = listFiles(id.root, id.isGit)
    if (files) {
      // Drop paths that no longer exist (deleted but not staged): tar would
      // fail on them. `lstat`, not `exists`: a symlink whose target is
      // missing is still a tracked file and must be uploaded.
      const existing = files
        .toString('utf8')
        .split('\0')
        .filter((p) => p !== '' && entryExists(join(id.root, p)))
      const list = join(scratch, 'files')
      writeFileSync(list, existing.join('\0'))
      // `--no-recursion`: a listed directory (a populated submodule, or a
      // tracked file replaced by a directory) is archived as an empty
      // directory, never with its contents, which `ls-files` did not select
      // and may be ignored. The empty directory keeps the submodule's
      // gitlink from looking deleted in the sandbox.
      execFileSync('tar', ['-czf', tree, '--no-recursion', '--null', '-T', list], {
        cwd: id.root,
        stdio: ['ignore', 'ignore', 'inherit'],
      })
    } else {
      execFileSync('tar', ['-czf', tree, '.'], { cwd: id.root, stdio: ['ignore', 'ignore', 'inherit'] })
    }

    let gitDir: string | null = null
    if (id.isGit) {
      const clone = join(scratch, 'clone')
      const rawOrigin = git(id.root, ['remote', 'get-url', 'origin'])
      const origin = rawOrigin ? sanitizeRemoteUrl(rawOrigin) : null
      if (rawOrigin && origin === null) {
        process.stderr.write('temps run: the origin URL holds credentials that could not be removed; the sandbox clone has no origin remote\n')
      }
      if (git(id.root, ['rev-parse', '-q', '--verify', 'HEAD']) !== null) {
        const args = ['clone', '--quiet', '--no-checkout', '--depth', '1']
        if (id.branch) args.push('--branch', id.branch)
        execFileSync('git', [...args, `file://${id.root}`, clone], { stdio: 'ignore' })
        if (origin) {
          execFileSync('git', ['-C', clone, 'remote', 'set-url', 'origin', origin], { stdio: 'ignore' })
        } else {
          execFileSync('git', ['-C', clone, 'remote', 'remove', 'origin'], { stdio: 'ignore' })
        }
      } else {
        // No commit yet (a fresh `git init`): there is nothing to clone, so
        // start an empty repository on the same unborn branch.
        execFileSync('git', ['init', '--quiet', clone], { stdio: 'ignore' })
        if (id.branch) {
          execFileSync('git', ['-C', clone, 'symbolic-ref', 'HEAD', `refs/heads/${id.branch}`], { stdio: 'ignore' })
        }
        if (origin) execFileSync('git', ['-C', clone, 'remote', 'add', 'origin', origin], { stdio: 'ignore' })
      }
      // Files staged with `git add -f` although ignored: the clone has only
      // HEAD, so without this they would be ignored in the sandbox and
      // neither the baseline nor a pull would ever see them.
      const forced = forcedFiles(id.root)
      if (forced.length > 0) writeFileSync(join(clone, '.git', FORCED_LIST), forced.join('\0'))
      gitDir = join(scratch, 'git.tgz')
      execFileSync('tar', ['-czf', gitDir, '.git'], { cwd: clone, stdio: ['ignore', 'ignore', 'inherit'] })
      rmSync(clone, { recursive: true, force: true })
    }
    return { tree, gitDir, dispose }
  } catch (e) {
    dispose()
    throw e
  }
}

/**
 * Largest piece sent in one `/fs/write`. Two encodings must fit 64 MiB with
 * room for their envelopes: the HTTP body (base64, +1/3; the route caps
 * bodies at 64 MiB) and, on Firecracker, the VM agent's RPC frame (hex, x2;
 * `MAX_FRAME_BYTES` is 64 MiB). 16 MiB is 32 MiB of hex.
 */
export const UPLOAD_CHUNK_BYTES = 16 * 1024 * 1024

/** The smaller of the two 64 MiB limits a piece passes through. */
export const UPLOAD_TRANSPORT_LIMIT_BYTES = 64 * 1024 * 1024

/**
 * A file's contents in pieces of at most `size`, read as they are needed so
 * only one piece is in memory at a time. An empty file yields one empty
 * piece, so the receiving side always has something to concatenate.
 */
export function* filePieces(path: string, size = UPLOAD_CHUNK_BYTES): Generator<Buffer> {
  const fd = openSync(path, 'r')
  try {
    const buf = Buffer.alloc(size)
    let any = false
    for (;;) {
      const n = readSync(fd, buf, 0, size, null)
      if (n === 0) break
      any = true
      yield Buffer.from(buf.subarray(0, n))
    }
    if (!any) yield Buffer.alloc(0)
  } finally {
    closeSync(fd)
  }
}

/**
 * The sync point: a commit holding the tree last synced, under a ref of its
 * own. A ref, not a file holding the tree id, because only refs keep
 * objects alive: the tree usually includes uncommitted changes, so nothing
 * else points at it and `git gc` in a long-lived sandbox would delete it.
 * It shows up in `git log --all` as "temps run sync point".
 */
export const BASELINE_REF = 'refs/temps-run/baseline'


/**
 * Shell that snapshots the sandbox's working tree into a temporary index
 * and sets `$now` to its tree id. Any failure (an unreadable file, a full
 * disk) stops the script with exit 4 and git's own message on stderr: a
 * snapshot that silently left files out would produce a patch that reverts
 * them locally.
 *
 * The index starts from the last sync point, not the sandbox's own index:
 * a file synced before stays in the snapshot until it is really deleted,
 * even if the agent's `.gitignore` now ignores it (otherwise the patch would
 * delete the local copy). Files the sandbox's index tracks although ignored
 * (`git add -f`) are added too.
 */
const SNAPSHOT_TREE = [
  'idx=$(mktemp) || exit 4',
  'rm -f "$idx"',
  `if b=$(git rev-parse -q --verify '${BASELINE_REF}^{tree}'); then`,
  '  GIT_INDEX_FILE="$idx" git read-tree "$b" || { rm -f "$idx"; echo "could not snapshot the sandbox working tree (git read-tree failed)" >&2; exit 4; }',
  'else',
  '  cp .git/index "$idx" 2>/dev/null || true',
  'fi',
  'GIT_INDEX_FILE="$idx" git add -A >/dev/null || { rm -f "$idx"; echo "could not snapshot the sandbox working tree (git add failed)" >&2; exit 4; }',
  'git ls-files -z --cached --ignored --exclude-standard | GIT_INDEX_FILE="$idx" git update-index -z --add --remove --stdin || { rm -f "$idx"; echo "could not snapshot the sandbox working tree (git update-index failed)" >&2; exit 4; }',
  'now=$(GIT_INDEX_FILE="$idx" git write-tree) || { rm -f "$idx"; echo "could not snapshot the sandbox working tree (git write-tree failed)" >&2; exit 4; }',
  'rm -f "$idx"',
]

/** Shell that records the tree in `$now` as the sync point. */
const RECORD_BASELINE = [
  'c=$(GIT_AUTHOR_NAME=temps-run GIT_AUTHOR_EMAIL=temps-run@localhost GIT_COMMITTER_NAME=temps-run GIT_COMMITTER_EMAIL=temps-run@localhost ' +
    'git commit-tree --no-gpg-sign "$now" -m "temps run sync point") || { echo "could not record the sync point (git commit-tree failed)" >&2; exit 6; }',
  `git update-ref -m "temps run sync" ${BASELINE_REF} "$c" || { echo "could not record the sync point (git update-ref failed)" >&2; exit 6; }`,
]

/** Script that records the tree a later `pull` diffs against. */
export function baselineScript(dir: string): string {
  return [
    `cd ${shq(dir)} || exit 1`,
    'git rev-parse --git-dir >/dev/null 2>&1 || exit 0',
    ...SNAPSHOT_TREE,
    ...RECORD_BASELINE,
  ].join('\n')
}

/** Pieces the patch is cut into, each fetched with one `/fs/read`. */
export const PATCH_PART_BYTES = 8 * 1024 * 1024

/** A fresh directory in the sandbox for one pull's patch pieces. */
export function pullOutDir(): string {
  return `/home/temps/.cache/temps-run/pull-${randomBytes(6).toString('hex')}`
}

/**
 * Script that writes a binary patch of everything changed since the sync
 * point to `outDir`, cut into {@link PATCH_PART_BYTES} pieces, and prints
 * one line: the tree id it describes, the patch size and git's blob hash of
 * the patch, then the piece names, one per line.
 *
 * The patch itself never crosses the exec API: exec output is text (bytes
 * that are not UTF-8 would be replaced) and capped, so a big change set
 * would be cut short. The caller reads the pieces as files and checks size
 * and hash before applying. It never touches the agent's own index, and
 * leaves the sync point alone: the caller moves it with `advanceScript` only
 * once the patch applied.
 */
export function pullScript(dir: string, outDir: string): string {
  const out = shq(outDir)
  return [
    `cd ${shq(dir)} || exit 1`,
    `base=$(git rev-parse -q --verify '${BASELINE_REF}^{tree}') || { echo "no sync point: this sandbox was not set up by temps run" >&2; exit 3; }`,
    ...SNAPSHOT_TREE,
    `mkdir -p ${out} || exit 5`,
    `git diff --binary --full-index "$base" "$now" > ${out}/patch || { echo "git diff failed" >&2; exit 5; }`,
    `size=$(wc -c < ${out}/patch | tr -d ' ') || exit 5`,
    `hash=$(git hash-object --no-filters ${out}/patch) || exit 5`,
    `(cd ${out} && split -b ${PATCH_PART_BYTES} -a 4 patch part. && rm -f patch) || { echo "could not split the patch" >&2; exit 5; }`,
    'echo "$now $size $hash"',
    `cd ${out} && ls | grep '^part\.' | sort`,
    'exit 0',
  ].join('\n')
}

/** Script that removes a pull's patch pieces. */
export function pullCleanupScript(outDir: string): string {
  return `rm -f ${shq(outDir)}/part.* ${shq(outDir)}/patch; rmdir ${shq(outDir)} 2>/dev/null; true`
}

export interface PullHeader {
  tree: string
  size: number
  hash: string
  parts: string[]
}

/** Parse what `pullScript` prints. */
export function parsePullOutput(stdout: string): PullHeader {
  const lines = stdout.split('\n').filter((l) => l.trim() !== '')
  const m = /^([0-9a-f]{40}|[0-9a-f]{64}) (\d+) ([0-9a-f]{40}|[0-9a-f]{64})$/.exec((lines[0] ?? '').trim())
  if (!m) {
    throw new Error(`unexpected output from the sandbox while syncing: ${JSON.stringify(stdout.slice(0, 120))}`)
  }
  const parts = lines.slice(1).map((l) => l.trim())
  if (parts.some((p) => !/^part\.[a-z]+$/.test(p))) {
    throw new Error(`unexpected patch piece names from the sandbox: ${JSON.stringify(parts.slice(0, 5))}`)
  }
  return { tree: m[1] as string, size: Number(m[2]), hash: m[3] as string, parts }
}

/**
 * Git's blob id of a patch fed in pieces: the header needs the total size,
 * which the sandbox reports up front. SHA-1 or SHA-256 to match `expected`.
 */
export function blobHasher(size: number, expected: string): Hash {
  return createHash(expected.length === 64 ? 'sha256' : 'sha1').update(`blob ${size}\0`)
}

/** Script that moves the sync point to `tree` after a successful pull. */
export function advanceScript(dir: string, tree: string): string {
  return [`cd ${shq(dir)} || exit 1`, `now=${shq(tree)}`, ...RECORD_BASELINE].join('\n')
}

function fileDigest(path: string): string {
  const h = createHash('sha256')
  for (const piece of filePieces(path)) h.update(piece)
  return h.digest('hex')
}

/**
 * Apply a patch file from `pull` to the local checkout, without loading it
 * into memory. When it does not apply, it is kept at `saveTo` (default: a
 * new file in the temp dir) for applying by hand. A patch is everything
 * since the sync point, so the latest one replaces any earlier copy, and a
 * copy that is already there unchanged is reported as `repeated`: a
 * periodic sync stuck on one conflict neither fills the disk nor repeats
 * itself.
 */
export function applyPatchFile(
  root: string,
  file: string,
  saveTo?: string,
): { ok: boolean; message: string; repeated?: boolean } {
  if (statSync(file).size === 0) return { ok: true, message: 'No changes in the sandbox since the last sync.' }
  const res = spawnSync('git', ['apply', '--binary', '--whitespace=nowarn', file], { cwd: root, encoding: 'utf8' })
  if (res.status === 0) {
    const stat = spawnSync('git', ['apply', '--numstat', file], { cwd: root, encoding: 'utf8' })
    const files = stat.status === 0 ? stat.stdout.split('\n').filter((l) => l.trim() !== '').length : 0
    return { ok: true, message: `Applied ${files} changed file(s) from the sandbox.` }
  }
  // Already applied, typically by hand from the copy saved after a
  // conflict: the checkout has these changes, so the sync can move on.
  const reverse = spawnSync('git', ['apply', '--binary', '--reverse', '--check', file], { cwd: root, encoding: 'utf8' })
  if (reverse.status === 0) {
    return { ok: true, message: "The sandbox's changes are already in the checkout; recorded them as synced." }
  }
  const saved = saveTo ?? join(tmpdir(), `temps-run-${Date.now()}.patch`)
  const repeated =
    existsSync(saved) && statSync(saved).size === statSync(file).size && fileDigest(saved) === fileDigest(file)
  if (!repeated) {
    mkdirSync(dirname(saved), { recursive: true, mode: 0o700 })
    const tmp = `${saved}.${process.pid}.tmp`
    copyFileSync(file, tmp)
    renameSync(tmp, saved)
  }
  return {
    ok: false,
    repeated,
    message:
      `Could not apply the sandbox's changes cleanly (${(res.stderr ?? '').trim()}). ` +
      `The patch is saved at ${saved}; apply it by hand with \`git apply --3way ${saved}\`. ` +
      'Syncing resumes once it is applied; if you resolve it differently, run `temps sandbox pull --mark-synced`.',
  }
}

/** {@link applyPatchFile} for a patch already in memory. */
export function applyPatch(root: string, patch: Buffer): { ok: boolean; message: string } {
  const dir = mkdtempSync(join(tmpdir(), 'temps-run-apply-'))
  try {
    const file = join(dir, 'patch')
    writeFileSync(file, patch)
    return applyPatchFile(root, file)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}
