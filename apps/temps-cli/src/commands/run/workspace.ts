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
import { createHash, randomBytes } from 'node:crypto'
import {
  closeSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  renameSync,
  rmSync,
  statSync,
  unlinkSync,
  writeFileSync,
  writeSync,
} from 'node:fs'
import { tmpdir, homedir } from 'node:os'
import { dirname, join, relative, sep, posix } from 'node:path'

import { PIPE_HELPER_PATH } from './pipe.js'

/**
 * Why changes for `ws` must not be applied to its checkout now, or null if
 * they can be: the checkout has moved to another branch since the sandbox
 * was set up for it, and applying there would put the work on the wrong
 * branch.
 */
export function branchMismatch(ws: WorkspaceIdentity, sandboxId: string): string | null {
  if (!ws.isGit) return null
  const now = git(ws.root, ['symbolic-ref', '--quiet', '--short', 'HEAD'])
  if (now === ws.branch) return null
  const name = (b: string | null) => (b ? `branch ${b}` : 'a detached HEAD')
  return (
    `${ws.root} is now on ${name(now)}, and sandbox ${sandboxId} holds work for ${name(ws.branch)}. ` +
    `Switch back and run \`temps sandbox pull --sandbox ${sandboxId}\`.`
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

export function identifyWorkspace(cwd: string, apiUrl: string): WorkspaceIdentity {
  const top = git(cwd, ['rev-parse', '--show-toplevel'])
  if (!top) {
    return { root: cwd, branch: null, isGit: false, key: workspaceKey(apiUrl, cwd, null) }
  }
  const branch = git(top, ['symbolic-ref', '--quiet', '--short', 'HEAD'])
  return { root: top, branch, isGit: true, key: workspaceKey(apiUrl, top, branch) }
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

/**
 * Run `fn` holding an exclusive lock file (`O_EXCL`, so it works across
 * processes). A lock whose owner has exited, or that is older than
 * `staleMs`, is taken over, so a crashed run never wedges later ones.
 */
export async function withFileLock<T>(lock: string, fn: () => Promise<T> | T, opts: LockOptions = {}): Promise<T> {
  const timeoutMs = opts.timeoutMs ?? 30_000
  const staleMs = opts.staleMs ?? 60 * 60 * 1000
  const deadline = Date.now() + timeoutMs
  mkdirSync(dirname(lock), { recursive: true, mode: 0o700 })
  let warned = false
  for (;;) {
    try {
      const fd = openSync(lock, 'wx', 0o600)
      writeSync(fd, String(process.pid))
      closeSync(fd)
      break
    } catch (e) {
      if ((e as NodeJS.ErrnoException).code !== 'EEXIST') throw e
    }
    let stale = false
    try {
      const owner = Number(readFileSync(lock, 'utf8').trim())
      const age = Date.now() - statSync(lock).mtimeMs
      // An empty file is a lock being written right now, not a dead one.
      stale = age > staleMs || (Number.isInteger(owner) && owner > 0 && !pidAlive(owner))
    } catch {
      continue // released between our open and our read: try again
    }
    if (stale) {
      rmSync(lock, { force: true })
      continue
    }
    if (Date.now() > deadline) {
      throw new LockTimeoutError(lock)
    }
    if (!warned) {
      warned = true
      opts.onWait?.()
    }
    await new Promise((r) => setTimeout(r, 100))
  }
  try {
    return await fn()
  } finally {
    try {
      unlinkSync(lock)
    } catch {
      // already taken over as stale; nothing of ours to remove
    }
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

/** Whether a directory entry exists, without following a symlink. */
export function entryExists(path: string): boolean {
  try {
    lstatSync(path)
    return true
  } catch {
    return false
  }
}

export interface UploadBundle {
  /** Gzipped tar of the working tree. */
  tree: Buffer
  /** Gzipped tar of a one-commit `.git`, or null outside git. */
  gitDir: Buffer | null
}

/** Build the tarballs `upload` sends. */
export function buildUploadBundle(id: WorkspaceIdentity): UploadBundle {
  const scratch = mkdtempSync(join(tmpdir(), 'temps-run-'))
  try {
    let tree: Buffer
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
      tree = execFileSync('tar', ['-czf', '-', '--null', '-T', list], {
        cwd: id.root,
        maxBuffer: 1024 * 1024 * 1024,
      })
    } else {
      tree = execFileSync('tar', ['-czf', '-', '.'], {
        cwd: id.root,
        maxBuffer: 1024 * 1024 * 1024,
      })
    }

    let gitDir: Buffer | null = null
    if (id.isGit) {
      const clone = join(scratch, 'clone')
      const origin = git(id.root, ['remote', 'get-url', 'origin'])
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
      gitDir = execFileSync('tar', ['-czf', '-', '.git'], {
        cwd: clone,
        maxBuffer: 1024 * 1024 * 1024,
      })
    }
    return { tree, gitDir }
  } finally {
    rmSync(scratch, { recursive: true, force: true })
  }
}

/** Largest piece sent in one `/fs/write` (base64 grows it by a third; the route caps bodies at 64 MiB). */
export const UPLOAD_CHUNK_BYTES = 32 * 1024 * 1024

export function chunk(buf: Buffer, size = UPLOAD_CHUNK_BYTES): Buffer[] {
  const parts: Buffer[] = []
  for (let i = 0; i < buf.length; i += size) parts.push(buf.subarray(i, i + size))
  if (parts.length === 0) parts.push(Buffer.alloc(0))
  return parts
}

/**
 * Shell that snapshots the sandbox's working tree into a temporary index
 * and sets `$now` to its tree id. Any failure (an unreadable file, a full
 * disk) stops the script with exit 4 and git's own message on stderr: a
 * snapshot that silently left files out would produce a patch that reverts
 * them locally.
 */
const SNAPSHOT_TREE = [
  'idx=$(mktemp) || exit 4',
  'cp .git/index "$idx" 2>/dev/null || true',
  'GIT_INDEX_FILE="$idx" git add -A >/dev/null || { rm -f "$idx"; echo "could not snapshot the sandbox working tree (git add failed)" >&2; exit 4; }',
  'now=$(GIT_INDEX_FILE="$idx" git write-tree) || { rm -f "$idx"; echo "could not snapshot the sandbox working tree (git write-tree failed)" >&2; exit 4; }',
  'rm -f "$idx"',
]

/**
 * The sync point: a commit holding the tree last synced, under a ref of its
 * own. A ref, not a file holding the tree id, because only refs keep
 * objects alive: the tree usually includes uncommitted changes, so nothing
 * else points at it and `git gc` in a long-lived sandbox would delete it.
 * It shows up in `git log --all` as "temps run sync point".
 */
export const BASELINE_REF = 'refs/temps-run/baseline'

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

/**
 * Script that prints the tree id of the sandbox's working tree on the first
 * line, then a binary patch of everything changed since the baseline,
 * base64-encoded: the exec API returns text, and a patch can hold bytes that
 * are not UTF-8 (a Latin-1 source file), which would otherwise be replaced.
 * It never touches the agent's own index, and leaves the baseline alone: the
 * caller moves it forward with `advanceScript` only once the patch applied.
 */
export function pullScript(dir: string): string {
  return [
    `cd ${shq(dir)} || exit 1`,
    `base=$(git rev-parse -q --verify '${BASELINE_REF}^{tree}') || { echo "no sync point: this sandbox was not set up by temps run" >&2; exit 3; }`,
    ...SNAPSHOT_TREE,
    'patch=$(mktemp) || exit 5',
    'git diff --binary --full-index "$base" "$now" > "$patch" || { rm -f "$patch"; echo "git diff failed" >&2; exit 5; }',
    'base64 < "$patch" > "$patch.b64" || { rm -f "$patch" "$patch.b64"; echo "base64 failed" >&2; exit 5; }',
    'echo "$now"',
    'tr -d \'\\n\' < "$patch.b64"',
    'rc=$?',
    'rm -f "$patch" "$patch.b64"',
    'exit $rc',
  ].join('\n')
}

/** Split `pullScript` output into the tree id and the decoded patch. */
export function parsePullOutput(stdout: string): { tree: string; patch: Buffer } {
  const nl = stdout.indexOf('\n')
  const tree = (nl === -1 ? stdout : stdout.slice(0, nl)).trim()
  if (!/^[0-9a-f]{40,64}$/.test(tree)) {
    throw new Error(`unexpected output from the sandbox while syncing: ${JSON.stringify(stdout.slice(0, 120))}`)
  }
  const encoded = nl === -1 ? '' : stdout.slice(nl + 1).replace(/\s+/g, '')
  if (!/^[A-Za-z0-9+/]*={0,2}$/.test(encoded)) {
    throw new Error('unexpected output from the sandbox while syncing: the patch is not base64')
  }
  return { tree, patch: Buffer.from(encoded, 'base64') }
}

/** Script that moves the sync point to `tree` after a successful pull. */
export function advanceScript(dir: string, tree: string): string {
  return [`cd ${shq(dir)} || exit 1`, `now=${shq(tree)}`, ...RECORD_BASELINE].join('\n')
}

/** Apply a patch from `pull` to the local checkout. */
export function applyPatch(root: string, patch: Buffer): { ok: boolean; message: string } {
  if (patch.length === 0) return { ok: true, message: 'No changes in the sandbox since the last sync.' }
  const res = spawnSync('git', ['apply', '--binary', '--whitespace=nowarn', '-'], {
    cwd: root,
    input: patch,
  })
  if (res.status === 0) {
    const files = (patch.toString('latin1').match(/^diff --git /gm) ?? []).length
    return { ok: true, message: `Applied ${files} changed file(s) from the sandbox.` }
  }
  const saved = join(tmpdir(), `temps-run-${Date.now()}.patch`)
  writeFileSync(saved, patch)
  return {
    ok: false,
    message:
      `Could not apply the sandbox's changes cleanly (${(res.stderr ?? Buffer.alloc(0)).toString().trim()}). ` +
      `The patch is saved at ${saved}; apply it by hand with \`git apply --3way ${saved}\`.`,
  }
}
