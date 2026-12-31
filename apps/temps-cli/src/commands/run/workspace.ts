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
  chmodSync,
  closeSync,
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  readlinkSync,
  readSync,
  renameSync,
  rmSync,
  type Stats,
  statSync,
  writeFileSync,
  writeSync,
} from 'node:fs'
import { tmpdir, homedir } from 'node:os'
import { dirname, isAbsolute, join, relative, resolve, sep, posix } from 'node:path'
import { pathToFileURL } from 'node:url'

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
  // The full ref, cut at exactly `refs/heads/`: `--short` would answer
  // `heads/release` when a tag is also called `release`.
  const ref = git(root, ['symbolic-ref', '--quiet', 'HEAD'])
  const branch = ref?.startsWith('refs/heads/') ? ref.slice('refs/heads/'.length) : null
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
  // Only git's line ending comes off: a directory name may itself end in
  // whitespace, and trimming it would name a sibling checkout.
  if (res.status === 0) return res.stdout.replace(/\r?\n$/, '')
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
  // `detached:` cannot be a branch name (refs may not contain `:`), so a
  // branch never shares a key with a detached checkout.
  const revision = branch ?? (detachedAt ? `detached:${detachedAt}` : null)
  return { root: top, branch, detachedAt, isGit: true, key: workspaceKey(apiUrl, top, revision) }
}

/**
 * The links between directories and sandboxes. Only a missing file is an
 * empty registry: one that cannot be read or parsed throws, because taking
 * it for empty would let the next write replace every link with one (losing
 * the way back to work left in other sandboxes) and let a sync go ahead
 * without knowing whether its sandbox was replaced.
 */
export function readState(file = stateFile()): Record<string, WorkspaceRecord> {
  let text: string
  try {
    text = readFileSync(file, 'utf8')
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code === 'ENOENT') return {}
    throw stateError(file, (e as NodeJS.ErrnoException).code ?? (e as Error).message)
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(text)
  } catch (e) {
    throw stateError(file, `not valid JSON: ${(e as Error).message}`)
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw stateError(file, 'not a JSON object')
  }
  return parsed as Record<string, WorkspaceRecord>
}

function stateError(file: string, why: string): Error {
  return new Error(
    `Could not read ${file}, where temps run records which sandbox belongs to which directory (${why}). ` +
      'Nothing was changed or synced. Repair the file, or move it aside to start over ' +
      '(sandboxes it listed stay in `temps sandbox list`).',
  )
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
  /**
   * A lock whose owner cannot be read from it (an empty or garbled file)
   * is taken over once it is older than this. A lock naming a live process
   * is never taken over, however old: a long upload or a suspended laptop
   * still owns it.
   */
  staleMs?: number
  /** Called once if the lock is busy, to say what we are waiting for. */
  onWait?: () => void
}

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
 * removes it, and a lock whose owner has exited (or, for a file naming no
 * owner, one older than `staleMs`) is taken over with {@link takeOverStale},
 * so a crashed run never wedges later ones.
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
      if (Number.isInteger(owner) && owner > 0) {
        stale = !pidAlive(owner)
      } else {
        // No owner to ask: an empty file is usually a lock being written
        // right now, so only an old one is abandoned.
        stale = Date.now() - statSync(lock).mtimeMs > staleMs
      }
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
  try {
    return await fn()
  } finally {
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
  // `..` or `../x` is outside the root; `..cache` is a directory inside it.
  if (rel === '' || rel === '..' || rel.startsWith(`..${sep}`) || isAbsolute(rel)) return workDir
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
 * Shell that stops the program a `temps run` tab started. `TERM`, `INT` and
 * `HUP` ask it to exit and print `stopped` if it is already gone, `running`
 * if not. `KILL` ends it and everything it started (its process group, or
 * its direct children when it does not lead one, such as the agent under
 * the pipe helper), then prints `stopped` once it is gone or `running` if it
 * is still there after two seconds. Without a pid file it prints `unknown`.
 */
export type StopSignal = 'TERM' | 'INT' | 'HUP' | 'KILL'

export function stopScript(tab: string, signal: StopSignal): string {
  const pid = shq(pidFile(tab))
  // The signal the caller got goes on to the agent (the pipe helper passes
  // TERM, INT and HUP through), so it runs the matching handler.
  if (signal !== 'KILL') {
    // Also says whether it is gone yet, so a caller that lost the terminal
    // can still tell when the agent exited.
    return [
      `p=$(cat ${pid} 2>/dev/null) || { echo unknown; exit 0; }`,
      `kill -${signal} "$p" 2>/dev/null || { echo stopped; exit 0; }`,
      'kill -0 "$p" 2>/dev/null && echo running || echo stopped',
    ].join('\n')
  }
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

/** Where the command a tab runs is staged (see {@link launchCommand}). */
export function commandFile(tab: string, nonce = randomBytes(4).toString('hex')): string {
  return `/home/temps/.cache/temps-run/cmd/${tab}-${nonce}.sh`
}

/** The staged script for {@link commandFile}: it removes itself, then runs `cmd`. */
export function commandScript(cmd: string): string {
  return `rm -f "$0"\n${cmd}\n`
}

/**
 * What the terminal is asked to run: the staged command file, not the
 * command itself. The command holds the agent's whole argument list (a
 * long prompt, a launcher's configuration), and in the upgrade URL that
 * could exceed the server's or a proxy's URI limit. `exec`, so the tab's
 * pid stays the one the command records.
 */
export function launchCommand(file: string): string {
  return `exec sh ${shq(file)}`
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

/** The variable that proves a session's variables reached the command (see `buildRemoteCommand`). */
export const SESSION_TOKEN_VAR = 'TEMPS_RUN_SESSION'

const OLD_SERVER =
  'temps run: this Temps server did not pass the session variables (the agent credentials) to the sandbox; ' +
  'it predates them. Upgrade the server. The agent was not started.'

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
  /**
   * Expected in {@link SESSION_TOKEN_VAR}: without it the session's
   * variables did not arrive, and the agent is not started.
   */
  sessionToken?: string
}): string {
  const argv = [opts.binary, ...opts.args].map(shq).join(' ')
  const pid = pidFile(opts.tab)
  // `PERL_BADLANG=0`: with a LANG or LC_* the image has no locale for, perl
  // says so on the terminal as it starts, in the middle of the frames. It is
  // for the helper's own start only, so what the helper runs unsets it again.
  const runner = opts.tty ? 'exec' : `exec env PERL_BADLANG=0 perl ${shq(opts.helper ?? PIPE_HELPER_PATH)}`
  const start = opts.tty ? 'exec "$@"' : 'unset PERL_BADLANG; exec "$@"'
  const noDir = shq(
    `temps run: could not enter ${opts.dir} in the sandbox. It is where this directory maps to; ` +
      'run from the top of the checkout, or use --new to upload it again.',
  )
  const bin = shq(opts.binary)
  const missing = shq(`temps run: ${opts.binary} is not installed in the sandbox`)
  return [
    opts.sessionToken
      ? `[ "\${${SESSION_TOKEN_VAR}:-}" = ${shq(opts.sessionToken)} ] || { echo ${shq(OLD_SERVER)} >&2; exit 125; }; `
      : '',
    `mkdir -p /tmp/temps-run && echo $$ > ${shq(pid)}; `,
    // A directory made here after the upload, or one holding only ignored
    // files, is not in the sandbox yet: it exists here, so it does there.
    `{ mkdir -p ${shq(opts.dir)} 2>/dev/null; cd ${shq(opts.dir)} 2>/dev/null; } || { echo ${noDir} >&2; exit 127; }; `,
    opts.tty
      ? ''
      : 'command -v perl >/dev/null 2>&1 || { echo "temps run: piped mode needs perl in the sandbox image" >&2; exit 127; }; ',
    // Found the way it will be run (a login shell sets PATH), so the marker
    // below means the agent is really about to start.
    `if command -v bash >/dev/null 2>&1; then bash -lc 'command -v "$1" >/dev/null 2>&1' temps-run ${bin}; else command -v ${bin} >/dev/null 2>&1; fi || { echo ${missing} >&2; exit 127; }; `,
    // The marker: the launch, in both modes; in piped mode also the switch to frames.
    // Frames need a raw, silent PTY: in a cooked one control bytes are
    // eaten and input echoes into the output stream.
    opts.tty
      ? ''
      : 'stty raw -echo || { echo "temps run: piped mode needs a working stty in the sandbox image to put the terminal in raw mode" >&2; exit 127; }; ',
    `printf '\\033]777;temps-run-ready\\007'; `,
    `if command -v bash >/dev/null 2>&1; then ${runner} bash -lc '${start}' temps-run ${argv}; `,
    opts.tty ? `else ${runner} ${argv}; fi` : `else ${runner} sh -c '${start}' temps-run ${argv}; fi`,
  ].join('')
}

/**
 * Write the files to upload (tracked, plus untracked but not ignored) to
 * `out`, NUL separated, leaving out paths that no longer exist (deleted but
 * not staged), which tar would fail on. Streamed: git writes its list to a
 * file and it is filtered a piece at a time, so a checkout with millions of
 * files never has its list in memory. Names stay bytes, so a name that is not
 * UTF-8 is checked and archived as git spelt it.
 */
function writeUploadList(root: string, out: string): void {
  const raw = `${out}.all`
  const rawFd = openSync(raw, 'w', 0o600)
  try {
    execFileSync('git', ['ls-files', '-z', '--cached', '--others', '--exclude-standard'], {
      cwd: root,
      stdio: ['ignore', rawFd, 'inherit'],
    })
  } finally {
    closeSync(rawFd)
  }
  const outFd = openSync(out, 'w', 0o600)
  const sep = Buffer.from([0])
  const dirs = new Map<string, boolean>()
  const keep = (name: Buffer) => {
    // `lstat`, not `exists`: a symlink whose target is missing is still a
    // tracked file and must be uploaded.
    if (name.length === 0 || !checkoutEntryExists(root, name, dirs)) return
    writeAll(outFd, name)
    writeAll(outFd, sep)
  }
  try {
    let rest = Buffer.alloc(0)
    for (const piece of filePieces(raw, 1024 * 1024)) {
      const buf = rest.length > 0 ? Buffer.concat([rest, piece]) : piece
      let start = 0
      for (let end = buf.indexOf(0); end !== -1; end = buf.indexOf(0, start)) {
        keep(buf.subarray(start, end))
        start = end + 1
      }
      rest = Buffer.from(buf.subarray(start))
    }
    keep(rest)
  } finally {
    closeSync(outFd)
    rmSync(raw, { force: true })
  }
}

/**
 * Write all of `buf`: `writeSync` may write less (a full disk). A write that
 * makes no progress is an error.
 */
export function writeAll(
  fd: number,
  buf: Buffer,
  write: (fd: number, buf: Buffer, offset: number, length: number) => number = (f, b, o, l) => writeSync(f, b, o, l),
): void {
  let off = 0
  while (off < buf.length) {
    const n = write(fd, buf, off, buf.length - off)
    if (n <= 0) throw new Error(`could not write to disk (${off} of ${buf.length} bytes written)`)
    off += n
  }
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

/**
 * Whether a directory entry exists, without following a symlink. Only a
 * missing path is absence; any other failure (a directory without search
 * permission, an I/O error) throws with the path, because counting the
 * file as deleted would publish a workspace without it.
 */
export function entryExists(path: string | Buffer): boolean {
  try {
    lstatSync(path)
    return true
  } catch (e) {
    const code = (e as NodeJS.ErrnoException).code
    if (code === 'ENOENT' || code === 'ENOTDIR') return false
    const shown = typeof path === 'string' ? path : path.toString('utf8')
    throw new Error(`Could not check ${shown} for the upload (${code ?? (e as Error).message}); fix its permissions and try again.`)
  }
}

const DIR_CACHE_LIMIT = 4096

/**
 * Whether `name` (relative, as git spells it) is an entry of the checkout
 * at `root`: it exists ({@link entryExists}) and every directory on the way
 * to it is a real directory. A directory replaced by a symlink still has
 * its indexed files listed by git, and reading them through the link would
 * upload files from outside the checkout; such an entry counts as absent,
 * like a deleted one. A symlink that is itself the entry is kept. `dirs`
 * caches the answer per directory across calls, up to a few thousand.
 */
export function checkoutEntryExists(root: string, name: Buffer, dirs: Map<string, boolean>): boolean {
  const base = Buffer.from(`${root}/`)
  // Bounded: git lists paths sorted, so recent directories are the ones
  // asked about again; a checkout with more directories only re-checks some.
  if (dirs.size > DIR_CACHE_LIMIT) dirs.clear()
  for (let slash = name.indexOf(0x2f); slash !== -1; slash = name.indexOf(0x2f, slash + 1)) {
    const dir = name.subarray(0, slash)
    const key = dir.toString('latin1')
    let real = dirs.get(key)
    if (real === undefined) {
      const path = Buffer.concat([base, dir])
      try {
        real = lstatSync(path).isDirectory()
      } catch (e) {
        const code = (e as NodeJS.ErrnoException).code
        if (code !== 'ENOENT' && code !== 'ENOTDIR') {
          throw new Error(
            `Could not check ${path.toString('utf8')} for the upload (${code ?? (e as Error).message}); fix its permissions and try again.`,
          )
        }
        real = false
      }
      dirs.set(key, real)
    }
    if (!real) return false
  }
  return entryExists(Buffer.concat([base, name]))
}

/** Inside the uploaded `.git`: the paths {@link stageForcedScript} stages. */
const FORCED_LIST = 'temps-run-forced'

/**
 * Files staged as new although ignored (`git add -f`), that exist. Asks git
 * only about staged additions, which are few, rather than comparing against
 * every path in HEAD; any git failure is an error, so a forced file is never
 * silently left out.
 */
function forcedFiles(root: string): Buffer[] {
  const added = spawnSync('git', ['diff', '--cached', '--name-only', '-z', '--diff-filter=A', '--no-renames'], {
    cwd: root,
    maxBuffer: 64 * 1024 * 1024,
  })
  if (added.status !== 0) {
    throw new Error(`Could not list the files staged in ${root}: ${added.stderr?.toString().trim() || 'git diff failed'}`)
  }
  if (added.stdout.length === 0) return []
  // --no-index: a staged file still counts as ignored when its pattern matches.
  const ignored = spawnSync('git', ['check-ignore', '-z', '--no-index', '--stdin'], {
    cwd: root,
    input: added.stdout,
    maxBuffer: 64 * 1024 * 1024,
  })
  // 0: some are ignored; 1: none are.
  if (ignored.status === 1) return []
  if (ignored.status !== 0) {
    throw new Error(`Could not check which staged files in ${root} are ignored: ${ignored.stderr?.toString().trim()}`)
  }
  // Names stay bytes: one that is not UTF-8 would not survive a round trip
  // through a string, and the sandbox would stage a different name.
  const out: Buffer[] = []
  const dirs = new Map<string, boolean>()
  const all = ignored.stdout as Buffer
  let start = 0
  for (let end = all.indexOf(0); end !== -1 || start < all.length; end = all.indexOf(0, start)) {
    const name = all.subarray(start, end === -1 ? all.length : end)
    if (name.length > 0 && checkoutEntryExists(root, name, dirs)) out.push(Buffer.from(name))
    if (end === -1) break
    start = end + 1
  }
  return out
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

/**
 * Run the system tar in `cwd`. `COPYFILE_DISABLE` stops macOS tar adding a
 * `._name` member for every file with an extended attribute (the quarantine
 * mark of a download, a Finder tag). In the sandbox those would be real
 * files next to the source: in the agent's `git status`, picked up by test
 * globs, and part of the first sync point, so deleting one there makes a
 * patch that does not apply here.
 */
function archive(args: string[], cwd: string): void {
  execFileSync('tar', args, {
    cwd,
    stdio: ['ignore', 'ignore', 'inherit'],
    env: { ...process.env, COPYFILE_DISABLE: '1' },
  })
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
    if (id.isGit) {
      const list = join(scratch, 'files')
      writeUploadList(id.root, list)
      // `--no-recursion`: a listed directory (a populated submodule, or a
      // tracked file replaced by a directory) is archived as an empty
      // directory, never with its contents, which `ls-files` did not select
      // and may be ignored. The empty directory keeps the submodule's
      // gitlink from looking deleted in the sandbox.
      archive(['-czf', tree, '--no-recursion', '--null', '-T', list], id.root)
    } else {
      archive(['-czf', tree, '.'], id.root)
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
        // Encoded: a directory literally named `a%20b` must not become `a b`.
        execFileSync('git', [...args, pathToFileURL(id.root).href, clone], { stdio: 'ignore' })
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
      if (forced.length > 0) {
        const fd = openSync(join(clone, '.git', FORCED_LIST), 'w', 0o600)
        try {
          forced.forEach((name, i) => {
            if (i > 0) writeAll(fd, Buffer.from([0]))
            writeAll(fd, name)
          })
        } finally {
          closeSync(fd)
        }
      }
      gitDir = join(scratch, 'git.tgz')
      archive(['-czf', gitDir, '.git'], clone)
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
 *
 * The previous snapshot's index is kept in the git directory as
 * {@link SNAPSHOT_INDEX} and merged onto the sync point with
 * `read-tree -m`, which keeps the cached file metadata of every entry whose
 * contents match. `git add -A` then reads only files that changed, so a
 * periodic sync of an idle checkout does not re-hash it. A missing or
 * unusable cache falls back to a plain `read-tree`: slower, same result.
 */
export const SNAPSHOT_INDEX = 'temps-run-snapshot.index'

const SNAPSHOT_TREE = [
  `cache=$(git rev-parse --git-path ${SNAPSHOT_INDEX}) || { echo "could not snapshot the sandbox working tree (no git directory)" >&2; exit 4; }`,
  // Next to the cache, so the final rename is atomic; unique per run.
  'idx="$cache.$$.tmp"',
  'rm -f "$idx"',
  // Built from a tree, never copied from the agent's index: flags such as
  // assume-unchanged in it would hide edits from `git add`.
  `if b=$(git rev-parse -q --verify '${BASELINE_REF}^{tree}'); then :;`,
  "elif b=$(git rev-parse -q --verify 'HEAD^{tree}'); then :;",
  'else b=""; fi',
  'if [ -n "$b" ]; then',
  // `-p`: git tells a file changed in the same instant the index was
  // written by comparing with the index file's own time; a fresh copy's
  // time would hide such an edit.
  '  if [ -s "$cache" ] && cp -p "$cache" "$idx" 2>/dev/null && GIT_INDEX_FILE="$idx" git read-tree -m "$b" 2>/dev/null; then :;',
  '  else',
  '    rm -f "$idx"',
  '    GIT_INDEX_FILE="$idx" git read-tree "$b" || { rm -f "$idx"; echo "could not snapshot the sandbox working tree (git read-tree failed)" >&2; exit 4; }',
  '  fi',
  'fi',
  'GIT_INDEX_FILE="$idx" git add -A >/dev/null || { rm -f "$idx"; echo "could not snapshot the sandbox working tree (git add failed)" >&2; exit 4; }',
  // Listed into a file first: on the left of a pipe a failed listing would
  // go unnoticed and the snapshot would silently miss those files.
  'lst=$(mktemp) || { rm -f "$idx"; exit 4; }',
  'git ls-files -z --cached --ignored --exclude-standard > "$lst" || { rm -f "$idx" "$lst"; echo "could not snapshot the sandbox working tree (git ls-files failed)" >&2; exit 4; }',
  // The agent's index can still list a file it replaced by a directory
  // without staging that; update-index fails on it, and `git add` above has
  // already recorded the change. A directory with its own `.git` is a
  // submodule, which update-index does take.
  'if [ -s "$lst" ]; then',
  `  xargs -0 sh -c 'for p; do if [ -d "$p" ] && [ ! -L "$p" ] && [ ! -e "$p/.git" ]; then continue; fi; printf "%s\\0" "$p"; done' sh < "$lst" > "$lst.keep" && mv -f "$lst.keep" "$lst" || { rm -f "$idx" "$lst" "$lst.keep"; echo "could not snapshot the sandbox working tree (filtering ignored files failed)" >&2; exit 4; }`,
  'fi',
  'GIT_INDEX_FILE="$idx" git update-index -z --add --remove --stdin < "$lst" || { rm -f "$idx" "$lst"; echo "could not snapshot the sandbox working tree (git update-index failed)" >&2; exit 4; }',
  // A submodule that is not checked out is an empty directory, which
  // `git add` takes as unchanged. Uploads leave every submodule like that,
  // and an agent that checks out another commit moves, adds or removes one
  // only in its index, so for those directories the agent's index decides.
  // During a merge conflict its own side (stage 2) counts.
  'links() { LC_ALL=C grep -az "^160000 " "$1"; [ $? -le 1 ]; }',
  '{ GIT_INDEX_FILE="$idx" git ls-files -s -z > "$lst" && links "$lst" > "$lst.old" && git ls-files -s -z > "$lst" && links "$lst" > "$lst.new"; } ||' +
    ' { rm -f "$idx" "$lst" "$lst.old" "$lst.new"; echo "could not snapshot the sandbox working tree (listing submodules failed)" >&2; exit 4; }',
  'if [ -s "$lst.old" ] || [ -s "$lst.new" ]; then',
  `  each='side=$1; shift; t=$(printf "\\t"); for e; do p=\${e#*"$t"}; if [ ! -d "$p" ] || [ -L "$p" ] || [ -e "$p/.git" ]; then continue; fi; h=\${e%%"$t"*}; id=\${h#* }; id=\${id%% *}; case "$side\${h##* }" in old*) printf "0 %s\\t%s\\0" "$id" "$p";; new0|new2) printf "160000 %s\\t%s\\0" "$id" "$p";; esac; done'`,
  '  { xargs -0 sh -c "$each" sh old < "$lst.old" && xargs -0 sh -c "$each" sh new < "$lst.new"; } > "$lst" && GIT_INDEX_FILE="$idx" git update-index --replace -z --index-info < "$lst" ||' +
    ' { rm -f "$idx" "$lst" "$lst.old" "$lst.new"; echo "could not snapshot the sandbox working tree (recording submodules failed)" >&2; exit 4; }',
  'fi',
  'rm -f "$lst" "$lst.old" "$lst.new"',
  'now=$(GIT_INDEX_FILE="$idx" git write-tree) || { rm -f "$idx"; echo "could not snapshot the sandbox working tree (git write-tree failed)" >&2; exit 4; }',
  // Kept for the next snapshot; losing it only costs speed.
  'mv -f "$idx" "$cache" 2>/dev/null || rm -f "$idx"',
]

/** Shell that records the tree in `$now` as the sync point. */
const RECORD_BASELINE = [
  'c=$(GIT_AUTHOR_NAME=temps-run GIT_AUTHOR_EMAIL=temps-run@localhost GIT_COMMITTER_NAME=temps-run GIT_COMMITTER_EMAIL=temps-run@localhost ' +
    'git commit-tree --no-gpg-sign "$now" -m "temps run sync point") || { echo "could not record the sync point (git commit-tree failed)" >&2; exit 6; }',
  `git update-ref -m "temps run sync" ${BASELINE_REF} "$c" || { echo "could not record the sync point (git update-ref failed)" >&2; exit 6; }`,
]

/** Script that records the tree a later `pull` diffs against. */
export function baselineScript(dir: string, opts: { requireGit?: boolean } = {}): string {
  return [
    `cd ${shq(dir)} || exit 1`,
    // A plain directory has nothing to sync, unless git is required (marking
    // a sandbox synced), where its absence is an error.
    opts.requireGit
      ? `git rev-parse --git-dir >/dev/null 2>&1 || { echo "no git repository in ${dir.replace(/[`"$\\]/g, '')}" >&2; exit 3; }`
      : 'git rev-parse --git-dir >/dev/null 2>&1 || exit 0',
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
    // Every option the transfer format depends on is given here: the agent's
    // git config (`diff.noprefix`, `diff.context`, an external diff, color,
    // `diff.submodule`, a submodule's `ignore`) must not change it.
    'git diff --binary --full-index --no-renames --no-ext-diff --no-textconv --no-color --submodule=short --ignore-submodules=none -U3 ' +
      `--src-prefix=a/ --dst-prefix=b/ "$base" "$now" > ${out}/patch || { echo "git diff failed" >&2; exit 5; }`,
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
 * Undo git's C-style quoting of a path (`"a\\tb\\303\\251"`), to bytes.
 * `p` is read one char per byte (latin1), as patch lines are; an unquoted
 * path is returned as is.
 */
export function unquoteGitPath(p: string): Buffer {
  if (!(p.length >= 2 && p.startsWith('"') && p.endsWith('"'))) return Buffer.from(p, 'latin1')
  const body = p.slice(1, -1)
  const out: number[] = []
  const simple: Record<string, number> = { a: 7, b: 8, f: 12, n: 10, r: 13, t: 9, v: 11, '"': 34, '\\': 92 }
  for (let i = 0; i < body.length; i++) {
    const c = body[i] as string
    if (c !== '\\') {
      out.push(c.charCodeAt(0) & 0xff)
      continue
    }
    const next = body[i + 1] ?? ''
    if (/[0-7]/.test(next)) {
      out.push(Number.parseInt(body.slice(i + 1, i + 4), 8))
      i += 3
    } else {
      out.push(simple[next] ?? next.charCodeAt(0))
      i += 1
    }
  }
  return Buffer.from(out)
}

/**
 * The path of one side of a `diff --git` line's names, as bytes: `side` is
 * the name after `a/` (0) or `b/` (1). Quoted names are unambiguous; for
 * unquoted ones the two halves are equal (renames name their target on a
 * `rename to` line instead), which is how git itself splits them. Null
 * when the line cannot be read.
 */
function diffGitTarget(rest: string): Buffer | null {
  if (rest.startsWith('"')) {
    // a/... quoted: find its closing quote, then the second name.
    let i = 1
    while (i < rest.length && rest[i] !== '"') i += rest[i] === '\\' ? 2 : 1
    const second = rest.slice(i + 2)
    if (second.startsWith('"')) return stripSide(unquoteGitPath(second))
    return second.startsWith('b/') ? Buffer.from(second.slice(2), 'latin1') : null
  }
  if (rest.endsWith('"')) {
    const open = rest.lastIndexOf(' "')
    return open === -1 ? null : stripSide(unquoteGitPath(rest.slice(open + 1)))
  }
  // "a/NAME b/NAME": both halves the same length.
  if ((rest.length - 1) % 2 !== 0) return null
  const half = (rest.length - 1) / 2
  const first = rest.slice(0, half)
  const second = rest.slice(half + 1)
  if (!first.startsWith('a/') || !second.startsWith('b/') || first.slice(2) !== second.slice(2)) return null
  return Buffer.from(second.slice(2), 'latin1')
}

/** `b/name` (or `a/name`) without its side prefix. */
function stripSide(name: Buffer): Buffer | null {
  return name.length > 2 && name[1] === 0x2f && (name[0] === 0x61 || name[0] === 0x62) ? name.subarray(2) : null
}

/** A path from a `rename to`/`copy to`/`+++ b/` header line (raw or quoted), as bytes. */
function headerPath(raw: string, withSide: boolean): Buffer | null {
  const name = raw.startsWith('"') ? unquoteGitPath(raw) : Buffer.from(raw, 'latin1')
  return withSide ? stripSide(name) : name
}

/** Longest patch header line read; longer ones (a name past any OS limit) make the patch unreadable. */
const MAX_HEADER_LINE = 64 * 1024

/**
 * Call `onLine` with each line of `file` (latin1: one char per byte), with
 * bounded memory whatever the line lengths: a line longer than
 * `MAX_HEADER_LINE` is passed cut there, with `cut` set. Stops when
 * `onLine` returns false.
 */
function scanLines(file: string, onLine: (line: string, cut: boolean) => boolean): void {
  let head: Buffer[] = []
  let kept = 0
  let cut = false
  const take = (part: Buffer) => {
    const room = MAX_HEADER_LINE - kept
    if (part.length > room) cut = true
    if (room > 0) {
      const used = part.subarray(0, room)
      head.push(Buffer.from(used))
      kept += used.length
    }
  }
  for (const piece of filePieces(file, 1024 * 1024)) {
    let start = 0
    for (let end = piece.indexOf(0x0a); end !== -1; end = piece.indexOf(0x0a, start)) {
      take(piece.subarray(start, end))
      if (!onLine(Buffer.concat(head).toString('latin1'), cut)) return
      head = []
      kept = 0
      cut = false
      start = end + 1
    }
    take(piece.subarray(start))
  }
  if (kept > 0 || cut) onLine(Buffer.concat(head).toString('latin1'), cut)
}

/** Git's blob id of the entry at `path` (a symlink: of its target), as git hashes a file without filters. */
function entryBlobId(path: Buffer, st: Stats, algorithm: 'sha1' | 'sha256'): string {
  if (st.isSymbolicLink()) {
    const target = readlinkSync(path, { encoding: 'buffer' })
    return createHash(algorithm).update(`blob ${target.length}\0`).update(target).digest('hex')
  }
  const h = createHash(algorithm).update(`blob ${st.size}\0`)
  const fd = openSync(path, 'r')
  try {
    const buf = Buffer.alloc(1024 * 1024)
    for (let n = readSync(fd, buf, 0, buf.length, null); n > 0; n = readSync(fd, buf, 0, buf.length, null)) {
      h.update(buf.subarray(0, n))
    }
  } finally {
    closeSync(fd)
  }
  return h.digest('hex')
}

/**
 * The blob id git would store for `rel` (bytes, relative to `root`) after
 * its clean filters (line endings, attributes), or null when the name
 * cannot be passed to git on a line.
 */
function filteredBlobId(root: string, rel: Buffer): string | null {
  if (rel.includes(0x0a)) return null
  const res = spawnSync('git', ['hash-object', '--stdin-paths'], { cwd: root, input: Buffer.concat([rel, Buffer.from('\n')]) })
  return res.status === 0 ? res.stdout.toString().trim() : null
}

/** What a path must be for one side of a patch: absent, or present with a known content and mode. */
type PathExpectation = { absent: true; gitlink?: boolean } | { absent: false; blob: string | null; mode: string | null }

/** One file's change in a patch, as {@link patchCheckoutState} reads it. */
interface PatchSection {
  /** The path before (a rename's or copy's source; otherwise the same as `to`). */
  from: Buffer | null
  /** The path after. */
  to: Buffer | null
  oldBlob: string | null
  newBlob: string | null
  oldMode: string | null
  newMode: string | null
  created: boolean
  deleted: boolean
  renamed: boolean
  copied: boolean
  /** A header line could not be read. */
  unreadable: boolean
}

const ZERO_BLOB = /^0+$/

/** Git's mode for a submodule: the entry's id is a commit in it, not contents. */
const GITLINK_MODE = '160000'

/**
 * The commit a submodule of the checkout at `root` is on: its own HEAD when
 * it is checked out, otherwise the one the index records. Null when neither
 * can be told.
 */
function submoduleCommit(root: string, rel: string): string | null {
  if (existsSync(join(root, rel, '.git'))) return git(join(root, rel), ['rev-parse', '-q', '--verify', 'HEAD'])
  return /^160000 ([0-9a-f]+) /.exec(indexEntry(root, rel) ?? '')?.[1] ?? null
}

/** What the index of the checkout at `root` has at `rel` (`''`: nothing), or null when it cannot be told. */
function indexEntry(root: string, rel: string): string | null {
  return git(root, ['--literal-pathspecs', 'ls-files', '--stage', '--', rel])
}

/**
 * The submodules (or repositories nested in the checkout, which git records
 * the same way) a patch adds, removes or moves to another commit. A patch
 * names only the commit, and `git apply` skips it while reporting success,
 * so these can never be brought back by applying it.
 */
export function submoduleChanges(file: string): string[] {
  const found = new Set<string>()
  let path = ''
  let inHeader = false
  scanLines(file, (l, cut) => {
    if (l.startsWith('diff --git ')) {
      const target = cut ? null : diffGitTarget(l.slice('diff --git '.length))
      path = target?.toString() ?? 'an unreadable path'
      inHeader = true
    } else if (l.startsWith('@@') || l.startsWith('GIT binary patch') || l.startsWith('Binary files ')) {
      inHeader = false
    } else if (inHeader && /^(old mode|new mode|new file mode|deleted file mode|index \S+) 160000\s*$/.test(l)) {
      found.add(path)
    }
    return true
  })
  return [...found]
}

/**
 * Where the checkout at `root` stands against `file` (a
 * `git diff --binary --full-index` patch): `before` when every path the
 * patch touches is exactly as the patch expects to find it (content from
 * the left side of its `index` lines, modes, absent files), `after` when
 * every path is exactly what the patch makes of it, and `neither` when
 * the checkout matches neither, so whether the patch is in it cannot be
 * told (it was applied over local edits, or edited since). A path replaced
 * by another file type (a deletion and a creation in a row) is judged on
 * its final state. Unlike `git apply --reverse --check`, which a patch
 * passes both ways when its lines repeat and which only warns about modes,
 * this is exact. Reads the patch line by line with bounded memory, names
 * as bytes. Throws when `file` holds no file changes, or a file cannot be
 * read.
 */
export function patchCheckoutState(root: string, file: string): 'before' | 'after' | 'neither' {
  const prefix = Buffer.from(`${root}/`)
  const matches = (rel: Buffer | null, want: PathExpectation): boolean => {
    if (rel === null) return false
    const path = Buffer.concat([prefix, rel])
    let st: Stats | null
    try {
      st = lstatSync(path)
    } catch (e) {
      const code = (e as NodeJS.ErrnoException).code
      if (code !== 'ENOENT' && code !== 'ENOTDIR') throw e
      st = null
    }
    // Git tracks no directories: a directory where a file was (a file
    // replaced by a directory of files) is no file there.
    if (want.absent) {
      // Git may leave a removed submodule's directory behind. But one that
      // was never checked out is an empty directory too, so it is gone only
      // when the index no longer has it either.
      if (want.gitlink && st?.isDirectory()) {
        if (existsSync(Buffer.concat([path, Buffer.from('/.git')]))) return false
        const name = rel.toString()
        // A name that is not UTF-8 cannot be looked up: not known to be gone.
        const entry = Buffer.from(name).equals(rel) ? indexEntry(root, name) : null
        return entry !== null && !/^160000 /m.test(entry)
      }
      return st === null || st.isDirectory()
    }
    if (st === null) return false
    if (want.mode === GITLINK_MODE) {
      return st.isDirectory() && want.blob !== null && submoduleCommit(root, rel.toString()) === want.blob
    }
    if (want.mode === '120000' && !st.isSymbolicLink()) return false
    // Git reads only the owner's execute bit.
    if (
      (want.mode === '100755' || want.mode === '100644') &&
      (!st.isFile() || ((st.mode & 0o100) !== 0) !== (want.mode === '100755'))
    ) {
      return false
    }
    if (want.blob === null) return true
    const algorithm = want.blob.length === 64 ? 'sha256' : 'sha1'
    if (entryBlobId(path, st, algorithm).startsWith(want.blob)) return true
    // Written through a filter (autocrlf, attributes): compare as git stores it.
    return st.isFile() && (filteredBlobId(root, rel)?.startsWith(want.blob) ?? false)
  }
  const blobOrNull = (b: string | null) => (b !== null && !ZERO_BLOB.test(b) ? b : null)
  // A mode-only section names no content, and needs none: the mode is all it
  // changes. Once the file has it, whatever local edits it also holds, the
  // section is in the checkout and moving the sync point loses nothing.
  /** Expectations per path for each side; `pre` from `first`, `post` from `last` (the same section, or a type change's two). */
  const check = (first: PatchSection, last: PatchSection, side: 'pre' | 'post'): boolean => {
    if (first.unreadable || last.unreadable) return false
    if (side === 'pre') {
      if (first.created) return matches(first.to, { absent: true, gitlink: first.newMode === GITLINK_MODE })
      const ok = matches(first.from, { absent: false, blob: blobOrNull(first.oldBlob), mode: first.oldMode })
      return ok && (!first.renamed && !first.copied ? true : matches(first.to, { absent: true }))
    }
    if (last.deleted) return matches(last.from, { absent: true, gitlink: last.oldMode === GITLINK_MODE })
    // A pure rename or copy carries no content id, so what is at its target
    // cannot be proven to be it. Sync patches have none (`--no-renames`).
    if ((last.renamed || last.copied) && blobOrNull(last.newBlob) === null) return false
    const ok = matches(last.to, { absent: false, blob: blobOrNull(last.newBlob), mode: last.newMode })
    // A rename's source must be gone.
    return ok && (!last.renamed || matches(last.from, { absent: true }))
  }
  let sections = 0
  let before = true
  let after = true
  let held: PatchSection | null = null
  const judge = (first: PatchSection, last: PatchSection) => {
    sections++
    if (before) before = check(first, last, 'pre')
    if (after) after = check(first, last, 'post')
  }
  const finish = (sec: PatchSection) => {
    if (sec.from === null) sec.from = sec.to
    // A deletion followed by a creation of the same path is one type change.
    if (held) {
      const h = held
      held = null
      if (h.deleted && sec.created && h.from !== null && sec.to !== null && h.from.equals(sec.to)) {
        judge(h, sec)
        return
      }
      judge(h, h)
    }
    if (sec.deleted) held = sec
    else judge(sec, sec)
  }
  let cur: PatchSection | null = null
  let inHeader = false
  scanLines(file, (l, cut) => {
    if (l.startsWith('diff --git ')) {
      if (cur) finish(cur)
      cur = {
        from: null,
        to: cut ? null : diffGitTarget(l.slice('diff --git '.length)),
        oldBlob: null,
        newBlob: null,
        oldMode: null,
        newMode: null,
        created: false,
        deleted: false,
        renamed: false,
        copied: false,
        unreadable: cut,
      }
      inHeader = true
      return before || after
    }
    if (!inHeader || cur === null) return true
    const c: PatchSection = cur
    if (l.startsWith('@@') || l.startsWith('GIT binary patch') || l.startsWith('Binary files ')) {
      inHeader = false
    } else if (cut) {
      c.unreadable = true
    } else if (l.startsWith('old mode ')) c.oldMode = l.slice('old mode '.length).trim()
    else if (l.startsWith('new mode ')) c.newMode = l.slice('new mode '.length).trim()
    else if (l.startsWith('new file mode ')) {
      c.created = true
      c.newMode = l.slice('new file mode '.length).trim()
    } else if (l.startsWith('deleted file mode ')) {
      c.deleted = true
      c.oldMode = l.slice('deleted file mode '.length).trim()
    } else if (l.startsWith('index ')) {
      const m = /^index ([0-9a-f]+)\.\.([0-9a-f]+)(?: (\d+))?/.exec(l)
      if (!m) c.unreadable = true
      else {
        c.oldBlob = m[1] as string
        c.newBlob = m[2] as string
        if (m[3]) {
          c.oldMode ??= m[3]
          c.newMode ??= m[3]
        }
      }
    } else if (l.startsWith('rename from ')) {
      c.renamed = true
      c.from = headerPath(l.slice('rename from '.length), false)
    } else if (l.startsWith('rename to ')) c.to = headerPath(l.slice('rename to '.length), false)
    else if (l.startsWith('copy from ')) {
      c.copied = true
      c.from = headerPath(l.slice('copy from '.length), false)
    } else if (l.startsWith('copy to ')) c.to = headerPath(l.slice('copy to '.length), false)
    // git ends these lines with a tab when the name has a space; a name that
    // really ends in a tab is quoted, so the tab is never part of it.
    else if (l.startsWith('+++ ') && !l.startsWith('+++ /dev/null')) c.to = headerPath(l.slice(4).replace(/\t$/, ''), true)
    else if (l.startsWith('--- ') && !l.startsWith('--- /dev/null')) c.from = headerPath(l.slice(4).replace(/\t$/, ''), true)
    return true
  })
  if (cur) finish(cur)
  if (held) judge(held, held)
  if (sections === 0) throw new Error(`${file} holds no file changes`)
  return after ? 'after' : before ? 'before' : 'neither'
}

/**
 * Apply a patch file from `pull` to the local checkout, without loading it
 * into memory. When it does not apply, it is kept at `saveTo` (default: a
 * new file in the temp dir) for applying by hand. A patch is everything
 * since the sync point, so the latest one replaces any earlier copy, and a
 * copy that is already there unchanged is reported as `repeated`: a
 * periodic sync stuck on one conflict neither fills the disk nor repeats
 * itself. `partial`: git stopped while writing, and the checkout is neither
 * as it was nor as the patch leaves it. A patch that moves a submodule is
 * refused whole: git would skip that part, and recording it as synced would
 * lose it.
 */
export function applyPatchFile(
  root: string,
  file: string,
  saveTo?: string,
): { ok: boolean; message: string; repeated?: boolean; partial?: boolean } {
  if (statSync(file).size === 0) return { ok: true, message: 'No changes in the sandbox since the last sync.' }
  // Already applied, typically by hand from the copy saved after a conflict.
  // Asked before applying: a patch whose lines repeat would apply again.
  let inCheckout = false
  try {
    inCheckout = patchCheckoutState(root, file) === 'after'
  } catch {
    // Unreadable as a patch, or a file that cannot be read: git reports it.
  }
  if (inCheckout) {
    return { ok: true, message: "The sandbox's changes are already in the checkout; recorded them as synced." }
  }
  const submodules = submoduleChanges(file)
  if (submodules.length > 0) {
    const { saved, repeated } = keepPatch(file, saveTo)
    const names = submodules.slice(0, 5).map((s) => JSON.stringify(s)).join(', ')
    const more = submodules.length > 5 ? ` and ${submodules.length - 5} more` : ''
    return {
      ok: false,
      repeated,
      message:
        `Nothing was applied: the sandbox changed which commit a submodule or nested git repository is on (${names}${more}), ` +
        'and that cannot be brought back in a patch. If it is a repository the agent cloned into the workspace, remove it ' +
        'or add it to .gitignore in the sandbox. Otherwise push its commits from the sandbox and check them out here ' +
        '(or `git rm` a submodule the sandbox removed), ' +
        `then apply the rest with \`git apply --3way ${saved}\`. Syncing resumes once the checkout matches; ` +
        'if you resolve it differently, run `temps sandbox pull --mark-synced`.',
    }
  }
  // Checked first, which writes nothing: a failure after a passed check (a
  // read-only directory, a full disk) can have written some files already.
  const fits = spawnSync('git', ['apply', '--binary', '--check', file], { cwd: root, stdio: 'ignore' }).status === 0
  const res = spawnSync('git', ['apply', '--binary', '--whitespace=nowarn', file], { cwd: root, encoding: 'utf8' })
  if (res.status === 0) {
    const stat = spawnSync('git', ['apply', '--numstat', file], { cwd: root, encoding: 'utf8' })
    const files = stat.status === 0 ? stat.stdout.split('\n').filter((l) => l.trim() !== '').length : 0
    return { ok: true, message: `Applied ${files} changed file(s) from the sandbox.` }
  }
  let partial = false
  if (fits) {
    try {
      partial = patchCheckoutState(root, file) !== 'before'
    } catch {
      partial = true
    }
  }
  const { saved, repeated } = keepPatch(file, saveTo)
  if (partial) {
    return {
      ok: false,
      partial,
      message:
        `Applying the sandbox's changes stopped partway (${(res.stderr ?? '').trim()}); some files may already have them. ` +
        `The patch is saved at ${saved}. Fix the cause and finish it by hand, then run ` +
        '`temps sandbox pull --mark-synced`; or undo the files it changed and pull again.',
    }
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

/** Keep a copy of a patch that was not applied; `repeated` when the same copy was already there. */
function keepPatch(file: string, saveTo?: string): { saved: string; repeated: boolean } {
  const saved = saveTo ?? join(tmpdir(), `temps-run-${Date.now()}.patch`)
  const repeated =
    existsSync(saved) && statSync(saved).size === statSync(file).size && fileDigest(saved) === fileDigest(file)
  if (!repeated) {
    mkdirSync(dirname(saved), { recursive: true, mode: 0o700 })
    const tmp = `${saved}.${process.pid}.tmp`
    copyFileSync(file, tmp)
    // Owner only: a diff can hold private code or secrets.
    chmodSync(tmp, 0o600)
    renameSync(tmp, saved)
  }
  return { saved, repeated }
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
