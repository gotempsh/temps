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
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync, mkdirSync } from 'node:fs'
import { tmpdir, homedir } from 'node:os'
import { join, relative, sep, posix } from 'node:path'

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

export function writeState(state: Record<string, WorkspaceRecord>, file = stateFile()): void {
  mkdirSync(join(file, '..'), { recursive: true, mode: 0o700 })
  writeFileSync(file, `${JSON.stringify(state, null, 2)}\n`, { mode: 0o600 })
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
 * Printed by the remote command (piped mode only) once its PTY is raw. The
 * CLI holds stdin and drops output until it sees this, so nothing typed
 * ahead is echoed back and nothing before it reaches stdout. An OSC
 * sequence, so even a terminal that saw it would ignore it.
 */
export const READY_MARKER = '\u001b]777;temps-run-ready\u0007'

/**
 * The shell command the sandbox runs for one agent invocation.
 *
 * - Records its pid first, so the CLI can stop the agent when the caller
 *   kills `temps run` (an ADE closing a pane) instead of leaving it running.
 * - Without a local TTY the PTY is put in raw mode: no echo of what we send,
 *   no `\n` → `\r\n` rewriting, so machine-readable output (Claude's
 *   `--output-format stream-json`) arrives byte for byte.
 * - Runs through a login `bash` when there is one, because that is where
 *   the images put the agent CLIs on `PATH`.
 */
export function buildRemoteCommand(opts: {
  dir: string
  binary: string
  args: string[]
  tty: boolean
  tab: string
}): string {
  const argv = [opts.binary, ...opts.args].map(shq).join(' ')
  const pid = pidFile(opts.tab)
  return [
    opts.tty ? '' : `stty raw -echo 2>/dev/null; printf '\\033]777;temps-run-ready\\007'; `,
    `mkdir -p /tmp/temps-run && echo $$ > ${shq(pid)}; `,
    `cd ${shq(opts.dir)} || exit 127; `,
    `if command -v bash >/dev/null 2>&1; then exec bash -lc 'exec "$@"' temps-run ${argv}; `,
    `else exec ${argv}; fi`,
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
      // Drop paths that no longer exist (deleted but not staged): tar would fail on them.
      const existing = files
        .toString('utf8')
        .split('\0')
        .filter((p) => p !== '' && existsSync(join(id.root, p)))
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
      const src = `file://${id.root}`
      const args = ['clone', '--quiet', '--no-checkout', '--depth', '1']
      if (id.branch) args.push('--branch', id.branch)
      execFileSync('git', [...args, src, clone], { stdio: 'ignore' })
      const origin = git(id.root, ['remote', 'get-url', 'origin'])
      if (origin) {
        execFileSync('git', ['-C', clone, 'remote', 'set-url', 'origin', origin], {
          stdio: 'ignore',
        })
      } else {
        execFileSync('git', ['-C', clone, 'remote', 'remove', 'origin'], { stdio: 'ignore' })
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

/** Script that records the tree a later `pull` diffs against. */
export function baselineScript(dir: string): string {
  return [
    `cd ${shq(dir)} || exit 1`,
    'git rev-parse --git-dir >/dev/null 2>&1 || exit 0',
    'idx=$(mktemp)',
    'cp .git/index "$idx" 2>/dev/null || true',
    'GIT_INDEX_FILE="$idx" git add -A >/dev/null 2>&1',
    'GIT_INDEX_FILE="$idx" git write-tree > .git/temps-run-baseline',
    'rc=$?',
    'rm -f "$idx"',
    'exit $rc',
  ].join('\n')
}

/**
 * Script that prints the tree id of the sandbox's working tree on the first
 * line, then a binary patch of everything changed since the baseline. It
 * never touches the agent's own index, and leaves the baseline alone: the
 * caller moves it forward with `advanceScript` only once the patch applied.
 */
export function pullScript(dir: string): string {
  return [
    `cd ${shq(dir)} || exit 1`,
    'base=$(cat .git/temps-run-baseline 2>/dev/null) || { echo "no baseline: this sandbox was not set up by temps run" >&2; exit 3; }',
    'idx=$(mktemp)',
    'cp .git/index "$idx" 2>/dev/null || true',
    'GIT_INDEX_FILE="$idx" git add -A >/dev/null 2>&1',
    'now=$(GIT_INDEX_FILE="$idx" git write-tree)',
    'rm -f "$idx"',
    'echo "$now"',
    'git diff --binary --full-index "$base" "$now"',
  ].join('\n')
}

/** Split `pullScript` output into the tree id and the patch. */
export function parsePullOutput(stdout: string): { tree: string; patch: string } {
  const nl = stdout.indexOf('\n')
  const tree = (nl === -1 ? stdout : stdout.slice(0, nl)).trim()
  if (!/^[0-9a-f]{40,64}$/.test(tree)) {
    throw new Error(`unexpected output from the sandbox while syncing: ${JSON.stringify(stdout.slice(0, 120))}`)
  }
  return { tree, patch: nl === -1 ? '' : stdout.slice(nl + 1) }
}

/** Script that moves the baseline to `tree` after a successful pull. */
export function advanceScript(dir: string, tree: string): string {
  return `cd ${shq(dir)} && echo ${shq(tree)} > .git/temps-run-baseline`
}

/** Apply a patch from `pull` to the local checkout. */
export function applyPatch(root: string, patch: string): { ok: boolean; message: string } {
  if (patch.trim() === '') return { ok: true, message: 'No changes in the sandbox since the last sync.' }
  const res = spawnSync('git', ['apply', '--binary', '--whitespace=nowarn', '-'], {
    cwd: root,
    input: patch,
    encoding: 'utf8',
  })
  if (res.status === 0) {
    const files = (patch.match(/^diff --git /gm) ?? []).length
    return { ok: true, message: `Applied ${files} changed file(s) from the sandbox.` }
  }
  const saved = join(tmpdir(), `temps-run-${Date.now()}.patch`)
  writeFileSync(saved, patch)
  return {
    ok: false,
    message:
      `Could not apply the sandbox's changes cleanly (${res.stderr.trim()}). ` +
      `The patch is saved at ${saved}; apply it by hand with \`git apply --3way ${saved}\`.`,
  }
}
