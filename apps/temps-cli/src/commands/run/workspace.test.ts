// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import {
  chmodSync,
  closeSync,
  cpSync,
  openSync,
  writeSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  readlinkSync,
  rmSync,
  statSync,
  symlinkSync,
  utimesSync,
  writeFileSync,
} from 'node:fs'
import { randomBytes } from 'node:crypto'
import { tmpdir } from 'node:os'
import { basename, dirname, join } from 'node:path'

import {
  advanceScript,
  SNAPSHOT_INDEX,
  applyPatch,
  baselineScript,
  branchMismatch,
  buildRemoteCommand,
  buildUploadBundle,
  checkoutEntryExists,
  entryExists,
  commandFile,
  commandScript,
  filePieces,
  identifyWorkspace,
  launchCommand,
  parsePullOutput,
  PATCH_PART_BYTES,
  patchCheckoutState,
  pullScript,
  READY_MARKER,
  SESSION_TOKEN_VAR,
  readState,
  sanitizeRemoteUrl,
  remoteDir,
  shq,
  stageForcedScript,
  stopScript,
  takeOverStale,
  unquoteGitPath,
  updateState,
  UPLOAD_CHUNK_BYTES,
  UPLOAD_TRANSPORT_LIMIT_BYTES,
  withFileLock,
  workspaceKey,
  writeAll,
  writeState,
} from './workspace'
import { FRAME_EXIT, FRAME_STDOUT, FrameDecoder, PIPE_HELPER } from './pipe'
import { applyingFiles, conflictPatchFile, type SandboxOps, syncOnce } from './sync'

const dirs: string[] = []
function scratch(): string {
  const d = mkdtempSync(join(tmpdir(), 'temps-run-test-'))
  dirs.push(d)
  return d
}
afterEach(() => {
  for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
})

function sh(cwd: string, script: string): { code: number; stdout: string; stderr: string } {
  const r = spawnSync('sh', ['-c', script], { cwd, encoding: 'utf8' })
  return { code: r.status ?? -1, stdout: r.stdout, stderr: r.stderr }
}

function gitRepo(): string {
  const root = scratch()
  const g = (...args: string[]) => execFileSync('git', args, { cwd: root, stdio: 'ignore' })
  g('init', '-q', '-b', 'feature')
  g('config', 'user.email', 'dev@example.test')
  g('config', 'user.name', 'Dev')
  writeFileSync(join(root, '.gitignore'), 'node_modules/\n')
  writeFileSync(join(root, 'a.txt'), 'one\n')
  mkdirSync(join(root, 'src'))
  writeFileSync(join(root, 'src', 'b.txt'), 'two\n')
  g('add', '-A')
  g('commit', '-q', '-m', 'init')
  g('remote', 'add', 'origin', 'https://git.example.test/org/repo.git')
  return root
}

/** Run a pull the way the CLI does: the script, then the pieces read as files. */
function pullFrom(box: string): { code: number; stderr: string; tree: string; patch: Buffer } {
  const out = join(scratch(), 'pull')
  const r = sh(box, pullScript(box, out))
  if (r.code !== 0) return { code: r.code, stderr: r.stderr, tree: '', patch: Buffer.alloc(0) }
  const header = parsePullOutput(r.stdout)
  const patch = Buffer.concat(header.parts.map((p) => readFileSync(join(out, p))))
  expect(patch.length).toBe(header.size)
  return { code: 0, stderr: r.stderr, tree: header.tree, patch }
}

/** Unpack an upload bundle the way the sandbox does. */
function unpack(bundle: { tree: string; gitDir: string | null; dispose(): void }, into: string): void {
  try {
    execFileSync('tar', ['-xzf', bundle.tree, '-C', into])
    if (bundle.gitDir) {
      execFileSync('tar', ['-xzf', bundle.gitDir, '-C', into])
      execFileSync('git', ['-C', into, 'reset', '-q'])
      execFileSync('sh', ['-c', stageForcedScript(into)])
    }
  } finally {
    bundle.dispose()
  }
}

describe('workspace identity', () => {
  test('keys on the git root and branch, not the subdirectory', () => {
    const root = gitRepo()
    mkdirSync(join(root, 'src', 'deep'), { recursive: true })
    const a = identifyWorkspace(root, 'https://api.example.test')
    const b = identifyWorkspace(join(root, 'src', 'deep'), 'https://api.example.test')
    expect(b.key).toBe(a.key)
    expect(a.branch).toBe('feature')
    expect(a.isGit).toBe(true)
  })

  test('another branch or server is another sandbox', () => {
    expect(workspaceKey('https://a', '/r', 'main')).not.toBe(workspaceKey('https://a', '/r', 'dev'))
    expect(workspaceKey('https://a', '/r', 'main')).not.toBe(workspaceKey('https://b', '/r', 'main'))
  })

  test('outside git the directory itself is the workspace', () => {
    const d = scratch()
    const id = identifyWorkspace(d, 'https://api.example.test')
    expect(id.isGit).toBe(false)
    expect(id.root).toBe(d)
  })

  test('maps the local subdirectory into the sandbox work dir', () => {
    expect(remoteDir('/home/temps/workspace', '/u/repo', '/u/repo')).toBe('/home/temps/workspace')
    expect(remoteDir('/home/temps/workspace', '/u/repo', '/u/repo/src/x')).toBe(
      '/home/temps/workspace/src/x',
    )
    expect(remoteDir('/home/temps/workspace', '/u/repo', '/elsewhere')).toBe('/home/temps/workspace')
    // A directory whose name starts with two dots is still inside.
    expect(remoteDir('/home/temps/workspace', '/u/repo', '/u/repo/..cache')).toBe('/home/temps/workspace/..cache')
    expect(remoteDir('/home/temps/workspace', '/u/repo', '/u')).toBe('/home/temps/workspace')
  })

  test('state round-trips; only a missing file is empty, a corrupt one is refused and kept', async () => {
    const file = join(scratch(), 'state.json')
    expect(readState(file)).toEqual({})
    writeState(
      { k: { sandboxId: 'sbx_1', root: '/r', branch: null, apiUrl: 'u', createdAt: 't' } },
      file,
    )
    expect(readState(file).k?.sandboxId).toBe('sbx_1')
    writeFileSync(file, '{not json')
    expect(() => readState(file)).toThrow(/Could not read .*state\.json.*not valid JSON.*Nothing was changed or synced/)
    writeFileSync(file, '[]')
    expect(() => readState(file)).toThrow('not a JSON object')
    // A write that needs the old contents fails, leaving the file for repair.
    writeFileSync(file, '{not json')
    await expect(
      updateState((st) => {
        st.k2 = { sandboxId: 'sbx_2', root: '/r2', branch: null, apiUrl: 'u', createdAt: 't' }
      }, file),
    ).rejects.toThrow('Could not read')
    expect(readFileSync(file, 'utf8')).toBe('{not json')
  })

  test('concurrent updates keep every entry', async () => {
    const file = join(scratch(), 'state.json')
    // Each update reads, waits, then writes: without the lock the slower
    // writers would drop the others' entries.
    await Promise.all(
      Array.from({ length: 8 }, (_, i) =>
        updateState((state) => {
          const until = Date.now() + 5
          while (Date.now() < until) {
            // hold the read-modify-write open
          }
          state[`k${i}`] = { sandboxId: `sbx_${i}`, root: `/r${i}`, branch: null, apiUrl: 'u', createdAt: 't' }
        }, file),
      ),
    )
    expect(Object.keys(readState(file)).sort()).toEqual(['k0', 'k1', 'k2', 'k3', 'k4', 'k5', 'k6', 'k7'])
    expect(existsSync(`${file}.lock`)).toBe(false)
  })
})

describe('file lock', () => {
  test('a second holder waits for the first', async () => {
    const lock = join(scratch(), 'x.lock')
    const order: string[] = []
    let waited = false
    const first = withFileLock(lock, async () => {
      order.push('first start')
      await new Promise((r) => setTimeout(r, 300))
      order.push('first end')
    })
    await new Promise((r) => setTimeout(r, 50))
    const second = withFileLock(lock, () => order.push('second'), { onWait: () => (waited = true) })
    await Promise.all([first, second])
    expect(order).toEqual(['first start', 'first end', 'second'])
    expect(waited).toBe(true)
  })

  test('a lock left by a process that is gone is taken over', async () => {
    const lock = join(scratch(), 'x.lock')
    const dead = spawnSync('sh', ['-c', 'echo $$']).stdout.toString().trim()
    writeFileSync(lock, dead)
    expect(await withFileLock(lock, () => 'ran', { timeoutMs: 2000 })).toBe('ran')
  })

  test('releasing never removes a lock that is no longer ours', async () => {
    const lock = join(scratch(), 'x.lock')
    await withFileLock(lock, () => {
      // Taken over meanwhile (we looked stale to someone).
      writeFileSync(lock, '999999:someone-else')
    })
    expect(readFileSync(lock, 'utf8')).toBe('999999:someone-else')
  })

  test('an old lock whose owner is alive is never taken over', async () => {
    const lock = join(scratch(), 'x.lock')
    writeFileSync(lock, `${process.pid}:busy-owner`)
    const old = new Date(Date.now() - 24 * 3600 * 1000)
    utimesSync(lock, old, old)
    await expect(withFileLock(lock, () => 'ran', { timeoutMs: 300, staleMs: 1 })).rejects.toThrow(lock)
    expect(readFileSync(lock, 'utf8')).toBe(`${process.pid}:busy-owner`)
  })

  test('an old lock that names no owner is taken over', async () => {
    const lock = join(scratch(), 'x.lock')
    writeFileSync(lock, '')
    const old = new Date(Date.now() - 24 * 3600 * 1000)
    utimesSync(lock, old, old)
    expect(await withFileLock(lock, () => 'ran', { timeoutMs: 300 })).toBe('ran')
  })

  test('a stale lock replaced before the takeover is left alone', () => {
    const lock = join(scratch(), 'x.lock')
    writeFileSync(lock, '123:new-owner')
    // We judged an older content stale; the file now holds a new owner's.
    expect(takeOverStale(lock, '42:dead-owner')).toBe(false)
    expect(readFileSync(lock, 'utf8')).toBe('123:new-owner')
    writeFileSync(lock, '42:dead-owner')
    expect(takeOverStale(lock, '42:dead-owner')).toBe(true)
    expect(existsSync(lock)).toBe(false)
  })

  test('only one of two processes that judged the same lock stale removes it', () => {
    const lock = join(scratch(), 'x.lock')
    writeFileSync(lock, '42:dead-owner')
    // Another process is mid-takeover: it holds the guard.
    writeFileSync(`${lock}.takeover`, '')
    expect(takeOverStale(lock, '42:dead-owner')).toBe(false)
    expect(readFileSync(lock, 'utf8')).toBe('42:dead-owner')
    // It took the lock over and acquired it; we judged the old content stale.
    rmSync(`${lock}.takeover`)
    writeFileSync(lock, `${process.pid}:winner`)
    expect(takeOverStale(lock, '42:dead-owner')).toBe(false)
    expect(readFileSync(lock, 'utf8')).toBe(`${process.pid}:winner`)
    expect(existsSync(`${lock}.takeover`)).toBe(false)
  })

  test('a takeover guard left by a dead process does not block takeovers forever', () => {
    const lock = join(scratch(), 'x.lock')
    writeFileSync(lock, '42:dead-owner')
    writeFileSync(`${lock}.takeover`, '')
    const old = new Date(Date.now() - 60_000)
    utimesSync(`${lock}.takeover`, old, old)
    expect(takeOverStale(lock, '42:dead-owner')).toBe(false)
    expect(takeOverStale(lock, '42:dead-owner')).toBe(true)
  })

  test('a lock path that cannot be read fails instead of spinning', async () => {
    const lock = join(scratch(), 'x.lock')
    mkdirSync(lock)
    const started = Date.now()
    await expect(withFileLock(lock, () => 'ran', { timeoutMs: 0 })).rejects.toThrow(`Could not read the lock file ${lock}`)
    expect(Date.now() - started).toBeLessThan(1000)
  })

  test('a live holder times out with the path to delete', async () => {
    const lock = join(scratch(), 'x.lock')
    writeFileSync(lock, String(process.pid))
    await expect(withFileLock(lock, () => 'ran', { timeoutMs: 300 })).rejects.toThrow(lock)
  })
})

test('a staged command runs from its file and removes it', () => {
  const d = scratch()
  const file = join(d, 'cmd.sh')
  writeFileSync(file, commandScript(`printf '%s|' ${shq('a b')} "$$" > ${shq(join(d, 'out'))}`))
  const r = spawnSync('sh', ['-c', `exec sh ${shq(file)}`], { encoding: 'utf8' })
  expect(r.status).toBe(0)
  expect(existsSync(file)).toBe(false)
  expect(readFileSync(join(d, 'out'), 'utf8')).toMatch(/^a b\|\d+\|$/)
  expect(commandFile('run-abc', 'n1')).toBe('/home/temps/.cache/temps-run/cmd/run-abc-n1.sh')
  expect(commandFile('run-abc')).not.toBe(commandFile('run-abc'))
  expect(launchCommand('/x/run-abc-n1.sh')).toBe("exec sh '/x/run-abc-n1.sh'")
})

test('a branch that shares its name with a tag is still named as the branch', () => {
  const root = gitRepo()
  execFileSync('git', ['-C', root, 'checkout', '-q', '-b', 'release'])
  execFileSync('git', ['-C', root, 'tag', 'release'])
  const ws = identifyWorkspace(root, 'u')
  expect(ws.branch).toBe('release')
  execFileSync('git', ['-C', root, 'tag', '-d', 'release'], { stdio: 'ignore' })
  // Adding or removing the tag does not change which sandbox it is.
  expect(identifyWorkspace(root, 'u').key).toBe(ws.key)
})

test('a checkout whose directory name ends in a space is not mistaken for its sibling', () => {
  const parent = scratch()
  for (const name of ['repo', 'repo ']) {
    execFileSync('git', ['init', '-q', '-b', 'main', join(parent, name)])
  }
  const spaced = identifyWorkspace(join(parent, 'repo '), 'u')
  const plain = identifyWorkspace(join(parent, 'repo'), 'u')
  expect(spaced.root.endsWith('repo ')).toBe(true)
  expect(spaced.root).not.toBe(plain.root)
  expect(spaced.key).not.toBe(plain.key)
})

test.skipIf(process.getuid?.() === 0)('a tracked file that cannot be checked stops the upload instead of being dropped', () => {
  const root = gitRepo()
  chmodSync(join(root, 'src'), 0o000)
  try {
    expect(() => buildUploadBundle(identifyWorkspace(root, 'u'))).toThrow(/Could not check .*src\/b\.txt for the upload \(EACCES\)/)
  } finally {
    chmodSync(join(root, 'src'), 0o755)
  }
})

test('a file deleted from the checkout is still left out of the upload', () => {
  expect(entryExists(join(scratch(), 'missing'))).toBe(false)
  expect(entryExists(join(scratch(), 'missing', 'below'))).toBe(false)
})

describe('stopping a tab', () => {
  test('KILL ends a program that ignores TERM and confirms it', async () => {
    const tab = `t${Date.now()}${Math.floor(Math.random() * 1000)}`
    mkdirSync('/tmp/temps-run', { recursive: true })
    const child = spawn('sh', ['-c', `trap "" TERM; echo $$ > /tmp/temps-run/${tab}.pid; while :; do sleep 0.1; done`], {
      stdio: 'ignore',
    })
    try {
      await new Promise((r) => setTimeout(r, 300))
      const term = sh('/', stopScript(tab, 'TERM'))
      expect(term.code).toBe(0)
      // It ignored the request, and the answer says so.
      expect(term.stdout.trim()).toBe('running')
      await new Promise((r) => setTimeout(r, 200))
      expect(child.exitCode).toBeNull()
      // Asynchronously, so this process can reap the killed child meanwhile.
      const out = await new Promise<string>((resolve) => {
        const k = spawn('sh', ['-c', stopScript(tab, 'KILL')])
        let text = ''
        k.stdout.on('data', (c: Buffer) => (text += c.toString()))
        k.on('close', () => resolve(text))
      })
      expect(out.trim()).toBe('stopped')
    } finally {
      child.kill('SIGKILL')
      rmSync(`/tmp/temps-run/${tab}.pid`, { force: true })
    }
  })

  test('KILL takes the whole process group, so an agent under the pipe helper goes too', async () => {
    const tab = `g${Date.now()}${Math.floor(Math.random() * 1000)}`
    mkdirSync('/tmp/temps-run', { recursive: true })
    // A group leader (like the tab's shell) with a child that ignores TERM.
    const leader = spawn(
      'sh',
      ['-c', `echo $$ > /tmp/temps-run/${tab}.pid; sh -c 'trap "" TERM; while :; do sleep 0.1; done' & wait`],
      { stdio: 'ignore', detached: true },
    )
    try {
      await new Promise((r) => setTimeout(r, 300))
      const kids = () => spawnSync('pgrep', ['-g', String(leader.pid)], { encoding: 'utf8' }).stdout.trim()
      expect(kids()).not.toBe('')
      // Under dash when there is one: the sandbox images' sh, and the strictest.
      const shell = existsSync('/bin/dash') ? '/bin/dash' : 'sh'
      const k = spawn(shell, ['-c', stopScript(tab, 'KILL').replace('command -v pkill', 'false')])
      await new Promise((r) => k.on('close', r))
      await new Promise((r) => setTimeout(r, 300))
      expect(kids()).toBe('')
    } finally {
      try {
        process.kill(-(leader.pid as number), 'SIGKILL')
      } catch {
        // gone
      }
      rmSync(`/tmp/temps-run/${tab}.pid`, { force: true })
    }
  })

  test('without a pid file a kill is not reported as done', () => {
    expect(sh('/', stopScript('t-no-such-tab', 'KILL')).stdout.trim()).toBe('unknown')
    expect(sh('/', stopScript('t-no-such-tab', 'TERM')).stdout.trim()).toBe('unknown')
  })

  test('a stop request for a program that already exited says it is gone', async () => {
    const tab = `x${Date.now()}${Math.floor(Math.random() * 1000)}`
    mkdirSync('/tmp/temps-run', { recursive: true })
    const child = spawn('sh', ['-c', `echo $$ > /tmp/temps-run/${tab}.pid`], { stdio: 'ignore' })
    await new Promise((r) => child.on('close', r))
    try {
      expect(sh('/', stopScript(tab, 'TERM')).stdout.trim()).toBe('stopped')
      expect(sh('/', stopScript(tab, 'INT')).stdout.trim()).toBe('stopped')
    } finally {
      rmSync(`/tmp/temps-run/${tab}.pid`, { force: true })
    }
  })
})

describe('remote command', () => {
  // Every command records its pid under its tab; each test's files go after it.
  const pidFiles: string[] = []
  const tabId = () => {
    const t = `t-test-${randomBytes(4).toString('hex')}`
    pidFiles.push(`/tmp/temps-run/${t}.pid`)
    return t
  }
  afterEach(() => {
    for (const f of pidFiles.splice(0)) rmSync(f, { force: true })
  })

  test('quotes every argument so the shell passes it through verbatim', () => {
    const d = scratch()
    const cmd = buildRemoteCommand({
      dir: d,
      binary: 'printf',
      args: ['%s|', "it's", '$HOME', 'a b', '"q"'],
      tty: true,
      tab: tabId(),
    })
    const r = sh('/', cmd)
    expect(r.code).toBe(0)
    // The start marker, then the agent's own output.
    expect(r.stdout).toBe(`${READY_MARKER}it's|$HOME|a b|"q"|`)
  })

  test('runs in the mapped directory and records its pid', () => {
    const d = scratch()
    const tab = tabId()
    const r = sh('/', buildRemoteCommand({ dir: d, binary: 'pwd', args: [], tty: true, tab }))
    expect(r.stdout.replace(READY_MARKER, '').trim()).toBe(d)
    expect(existsSync(`/tmp/temps-run/${tab}.pid`)).toBe(true)
    rmSync(`/tmp/temps-run/${tab}.pid`, { force: true })
  })

  test('only piped mode switches the PTY to raw and uses the pipe helper', () => {
    const base = { dir: '/w', binary: 'claude', args: [], tab: 't' }
    expect(buildRemoteCommand({ ...base, tty: false })).toContain('stty raw -echo')
    expect(buildRemoteCommand({ ...base, tty: false })).toContain('exec env PERL_BADLANG=0 perl')
    expect(buildRemoteCommand({ ...base, tty: true })).not.toContain('stty')
    expect(buildRemoteCommand({ ...base, tty: true })).not.toContain('perl')
  })

  test('piped mode prints the marker, then only frames', () => {
    const d = scratch()
    const helper = join(d, 'pipe.pl')
    writeFileSync(helper, PIPE_HELPER)
    // No terminal here: a stand-in stty that succeeds, as on a real PTY.
    const bin = scratch()
    writeFileSync(join(bin, 'stty'), '#!/bin/sh\nexit 0\n')
    chmodSync(join(bin, 'stty'), 0o755)
    const r = spawnSync(
      'sh',
      ['-c', buildRemoteCommand({ dir: d, binary: 'echo', args: ['hi'], tty: false, tab: tabId(), helper })],
      { cwd: '/', env: { ...process.env, PATH: `${bin}:${process.env.PATH}` } },
    )
    const marker = Buffer.from(READY_MARKER)
    expect(r.stdout.subarray(0, marker.length).equals(marker)).toBe(true)
    const frames = new FrameDecoder().push(r.stdout.subarray(marker.length))
    expect(frames.map((f) => [f.type, f.payload.toString()])).toEqual([
      [FRAME_STDOUT, 'hi\n'],
      [FRAME_EXIT, '0'],
    ])
    expect(r.status).toBe(0)
  })

  test('a directory that cannot be entered fails before the marker, so the message reaches the user', () => {
    // Under a file, so it cannot be made either.
    const file = join(scratch(), 'file')
    writeFileSync(file, '')
    const dir = join(file, 'sub')
    const r = spawnSync('sh', ['-c', buildRemoteCommand({ dir, binary: 'echo', args: [], tty: false, tab: tabId() })], {
      cwd: '/',
      encoding: 'utf8',
    })
    expect(r.status).toBe(127)
    expect(r.stdout).not.toContain(READY_MARKER)
    expect(r.stderr).toBe(
      `temps run: could not enter ${dir} in the sandbox. It is where this directory maps to; ` +
        'run from the top of the checkout, or use --new to upload it again.\n',
    )
  })

  test('a directory the sandbox does not have yet is made, as it exists where the run was started', () => {
    // Made here after the upload, or holding only ignored files.
    const dir = join(scratch(), 'packages', 'new')
    const tab = tabId()
    const r = sh('/', buildRemoteCommand({ dir, binary: 'pwd', args: [], tty: true, tab }))
    rmSync(`/tmp/temps-run/${tab}.pid`, { force: true })
    expect(r.code).toBe(0)
    expect(r.stdout.replace(READY_MARKER, '').trim()).toBe(dir)
  })

  test('a locale the sandbox does not have does not put a perl warning among the frames', () => {
    const d = scratch()
    const helper = join(d, 'pipe.pl')
    writeFileSync(helper, PIPE_HELPER)
    const bin = scratch()
    writeFileSync(join(bin, 'stty'), '#!/bin/sh\nexit 0\n')
    chmodSync(join(bin, 'stty'), 0o755)
    const tab = tabId()
    const r = spawnSync(
      'sh',
      // The terminal carries stderr too: perl's warning would land among the frames.
      ['-c', `{ ${buildRemoteCommand({ dir: d, binary: 'sh', args: ['-c', 'echo "${PERL_BADLANG-unset}"'], tty: false, tab, helper })}; } 2>&1`],
      { cwd: '/', env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, LC_ALL: 'xx_XX.UTF-8', LANG: 'xx_XX.UTF-8' } },
    )
    rmSync(`/tmp/temps-run/${tab}.pid`, { force: true })
    const marker = Buffer.from(READY_MARKER)
    const at = r.stdout.indexOf(marker)
    expect(at).toBeGreaterThanOrEqual(0)
    // Everything after the marker decodes, and the agent does not inherit the variable.
    const frames = new FrameDecoder().push(r.stdout.subarray(at + marker.length))
    expect(frames.filter((f) => f.type === FRAME_STDOUT || f.type === FRAME_EXIT).map((f) => [f.type, f.payload.toString()])).toEqual([
      [FRAME_STDOUT, 'unset\n'],
      [FRAME_EXIT, '0'],
    ])
  })

  test('an agent that is not installed fails before the start marker, in both modes', () => {
    for (const tty of [true, false]) {
      const r = sh('/', buildRemoteCommand({ dir: scratch(), binary: 'no-such-agent-xyz', args: [], tty, tab: tabId() }))
      expect(r.code).toBe(127)
      expect(r.stdout).not.toContain(READY_MARKER)
      expect(r.stderr).toContain('no-such-agent-xyz is not installed in the sandbox')
    }
  })

  test('with a session token the agent starts only if the session variables arrived', () => {
    const d = scratch()
    const cmd = buildRemoteCommand({ dir: d, binary: 'echo', args: ['started'], tty: true, tab: tabId(), sessionToken: 'tok123' })
    const without = spawnSync('sh', ['-c', cmd], { encoding: 'utf8', env: { PATH: process.env.PATH } })
    expect(without.status).toBe(125)
    expect(without.stdout).not.toContain('started')
    expect(without.stdout).not.toContain(READY_MARKER)
    expect(without.stderr).toContain('did not pass the session variables')
    const wrong = spawnSync('sh', ['-c', cmd], { encoding: 'utf8', env: { PATH: process.env.PATH, [SESSION_TOKEN_VAR]: 'other' } })
    expect(wrong.status).toBe(125)
    const ok = spawnSync('sh', ['-c', cmd], { encoding: 'utf8', env: { PATH: process.env.PATH, [SESSION_TOKEN_VAR]: 'tok123' } })
    expect(ok.status).toBe(0)
    expect(ok.stdout).toContain('started')
    rmSync('/tmp/temps-run/t2.pid', { force: true })
  })

  test('piped mode stops before the marker when the terminal cannot be made raw', () => {
    const bin = scratch()
    writeFileSync(join(bin, 'stty'), '#!/bin/sh\necho "stty: not a tty" >&2\nexit 1\n')
    chmodSync(join(bin, 'stty'), 0o755)
    const r = spawnSync('sh', ['-c', buildRemoteCommand({ dir: scratch(), binary: 'echo', args: ['hi'], tty: false, tab: tabId() })], {
      encoding: 'utf8',
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}` },
    })
    expect(r.status).toBe(127)
    expect(r.stdout).not.toContain(READY_MARKER)
    expect(r.stderr).toContain('needs a working stty')
    rmSync('/tmp/temps-run/t3.pid', { force: true })
  })

  test('shq survives single quotes', () => {
    expect(sh('/', `printf %s ${shq("a'b'c")}`).stdout).toBe("a'b'c")
  })
})

describe('upload and pull round trip', () => {
  test('uploads uncommitted and untracked work but not ignored files', () => {
    const root = gitRepo()
    writeFileSync(join(root, 'a.txt'), 'one, edited locally\n')
    writeFileSync(join(root, 'new.txt'), 'untracked\n')
    mkdirSync(join(root, 'node_modules'))
    writeFileSync(join(root, 'node_modules', 'big.js'), 'ignored\n')

    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)

    expect(readFileSync(join(box, 'a.txt'), 'utf8')).toBe('one, edited locally\n')
    expect(readFileSync(join(box, 'new.txt'), 'utf8')).toBe('untracked\n')
    expect(existsSync(join(box, 'node_modules'))).toBe(false)
    // The sandbox sees the same git state as the laptop: same branch, same
    // remote, and the local edit shows as a modification.
    const status = execFileSync('git', ['status', '--porcelain'], { cwd: box, encoding: 'utf8' })
    expect(status).toContain(' M a.txt')
    expect(status).toContain('?? new.txt')
    expect(execFileSync('git', ['branch', '--show-current'], { cwd: box, encoding: 'utf8' }).trim()).toBe(
      'feature',
    )
    expect(
      execFileSync('git', ['remote', 'get-url', 'origin'], { cwd: box, encoding: 'utf8' }).trim(),
    ).toBe('https://git.example.test/org/repo.git')
  })

  test('every archive is made without macOS extended-attribute members', () => {
    // A `tar` in front of the real one that notes what it was started with.
    const bin = scratch()
    const seen = join(bin, 'seen')
    writeFileSync(
      join(bin, 'tar'),
      '#!/bin/sh\nprintf "%s\\n" "${COPYFILE_DISABLE-unset}" >> "$TAR_SEEN"\nPATH="$TAR_REAL_PATH" exec tar "$@"\n',
      { mode: 0o755 },
    )
    const saved = { path: process.env.PATH, seen: process.env.TAR_SEEN, real: process.env.TAR_REAL_PATH }
    process.env.TAR_SEEN = seen
    process.env.TAR_REAL_PATH = saved.path
    process.env.PATH = `${bin}:${saved.path}`
    const members: string[] = []
    try {
      const root = gitRepo()
      // What macOS tar would turn into a `._a.txt` member.
      if (process.platform === 'darwin') execFileSync('xattr', ['-w', 'com.example.note', 'x', join(root, 'a.txt')])
      const plain = scratch()
      writeFileSync(join(plain, 'notes.txt'), 'outside git\n')
      if (process.platform === 'darwin') execFileSync('xattr', ['-w', 'com.example.note', 'x', join(plain, 'notes.txt')])
      for (const dir of [root, plain]) {
        const bundle = buildUploadBundle(identifyWorkspace(dir, 'u'))
        try {
          for (const file of [bundle.tree, bundle.gitDir]) {
            if (file) members.push(...execFileSync('tar', ['-tzf', file], { encoding: 'utf8', env: { ...process.env, PATH: saved.path } }).split('\n'))
          }
        } finally {
          bundle.dispose()
        }
      }
    } finally {
      for (const [key, value] of [['PATH', saved.path], ['TAR_SEEN', saved.seen], ['TAR_REAL_PATH', saved.real]] as const) {
        if (value === undefined) delete process.env[key]
        else process.env[key] = value
      }
    }
    // The tree and the `.git` of the checkout, and the tree of the plain folder.
    expect(readFileSync(seen, 'utf8')).toBe('1\n1\n1\n')
    expect(members).toContain('a.txt')
    expect(members.filter((m) => /(^|\/)\._/.test(m))).toEqual([])
  })

  test('a file list longer than one read piece is uploaded whole, minus deleted files', () => {
    const root = gitRepo()
    const dir = join(root, 'many')
    mkdirSync(dir)
    const long = 'x'.repeat(80)
    for (let i = 0; i < 15000; i++) writeFileSync(join(dir, `${long}-${i}.txt`), '')
    rmSync(join(root, 'src', 'b.txt')) // tracked, deleted, not staged
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(existsSync(join(box, 'many', `${long}-0.txt`))).toBe(true)
    expect(existsSync(join(box, 'many', `${long}-14999.txt`))).toBe(true)
    expect(readdirSync(join(box, 'many')).length).toBe(15000)
    expect(existsSync(join(box, 'src', 'b.txt'))).toBe(false)
  }, 60_000)

  test('never copies credentials from the origin URL into the sandbox clone', () => {
    const root = gitRepo()
    execFileSync('git', ['remote', 'set-url', 'origin', 'https://user:s3cret-token@git.example.test/org/repo.git'], {
      cwd: root,
    })
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(
      execFileSync('git', ['remote', 'get-url', 'origin'], { cwd: box, encoding: 'utf8' }).trim(),
    ).toBe('https://git.example.test/org/repo.git')
    expect(readFileSync(join(box, '.git', 'config'), 'utf8')).not.toContain('s3cret-token')
  })

  test('a tracked path that is now a directory is uploaded without its contents', () => {
    const root = gitRepo()
    rmSync(join(root, 'a.txt'))
    mkdirSync(join(root, 'a.txt'))
    writeFileSync(join(root, 'a.txt', 'secret.env'), 'TOKEN=1\n')
    writeFileSync(join(root, '.gitignore'), 'node_modules/\nsecret.env\n')
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(lstatSync(join(box, 'a.txt')).isDirectory()).toBe(true)
    expect(existsSync(join(box, 'a.txt', 'secret.env'))).toBe(false)
    expect(readFileSync(join(box, 'src', 'b.txt'), 'utf8')).toBe('two\n')
  })

  test('an ignored file staged with git add -f is synced from the start', () => {
    const root = gitRepo()
    mkdirSync(join(root, 'node_modules'))
    writeFileSync(join(root, 'node_modules', 'patched.js'), 'v1\n')
    execFileSync('git', ['-C', root, 'add', '-f', 'node_modules/patched.js'])
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(existsSync(join(box, '.git', 'temps-run-forced'))).toBe(false)
    expect(sh(box, baselineScript(box)).code).toBe(0)

    writeFileSync(join(box, 'node_modules', 'patched.js'), 'v2\n')
    const out = pullFrom(box)
    expect(out.code).toBe(0)
    expect(applyPatch(root, out.patch).ok).toBe(true)
    expect(readFileSync(join(root, 'node_modules', 'patched.js'), 'utf8')).toBe('v2\n')
  })

  test('the directory cache used while listing an upload stays bounded', () => {
    const root = gitRepo()
    const dirs = new Map<string, boolean>()
    for (let i = 0; i < 10000; i++) checkoutEntryExists(root, Buffer.from(`missing-${i}/file`), dirs)
    expect(dirs.size).toBeLessThanOrEqual(4097)
  })

  test('a directory replaced by a symlink does not upload the files it points at', () => {
    const root = gitRepo()
    mkdirSync(join(root, 'conf'))
    writeFileSync(join(root, 'conf', 'app.txt'), 'tracked\n')
    execFileSync('git', ['-C', root, 'add', 'conf/app.txt'])
    execFileSync('git', ['-C', root, '-c', 'user.email=t@example.test', '-c', 'user.name=T', 'commit', '-qm', 'conf'])
    const outside = join(scratch(), 'outside')
    mkdirSync(outside)
    writeFileSync(join(outside, 'app.txt'), 'outside the checkout\n')
    rmSync(join(root, 'conf'), { recursive: true })
    symlinkSync(outside, join(root, 'conf'))
    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    try {
      // The link itself is an untracked entry and is kept; nothing is read through it.
      const members = execFileSync('tar', ['-tzf', bundle.tree], { encoding: 'utf8' }).split('\n')
      expect(members).toContain('conf')
      expect(members.some((m) => m.startsWith('conf/'))).toBe(false)
    } finally {
      bundle.dispose()
    }
  })

  test('a force-added ignored file whose name is not UTF-8 is staged again under its own name', () => {
    const root = gitRepo()
    writeFileSync(join(root, '.gitignore'), '*.bin\n')
    const name = Buffer.concat([Buffer.from('data-'), Buffer.from([0xff]), Buffer.from('.bin')])
    try {
      writeFileSync(Buffer.concat([Buffer.from(`${root}/`), name]), 'v1\n')
    } catch (e) {
      // Some filesystems (APFS) accept only UTF-8 names; nothing to test there.
      console.log(`skipped: this filesystem refuses a non-UTF-8 name (${(e as NodeJS.ErrnoException).code})`)
      return
    }
    execFileSync('git', ['-C', root, 'add', '-f', '--pathspec-from-file=-', '--pathspec-file-nul'], {
      input: Buffer.concat([name, Buffer.from([0])]),
    })
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    const staged = execFileSync('git', ['-C', box, 'diff', '--cached', '--name-only', '-z'])
    expect(staged.includes(name)).toBe(true)
  })

  // Proof that unchanged files are not read again: one made unreadable
  // after the first snapshot (ctime ignored, so its cached metadata still
  // matches) would fail `git add` if it were. Root reads it regardless.
  test.skipIf(process.getuid?.() === 0)('a later snapshot reuses the cached index instead of re-reading unchanged files', () => {
    const root = gitRepo()
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    execFileSync('git', ['-C', box, 'config', 'core.trustctime', 'false'])
    // Older than the cache, or git re-reads it as "racily clean" anyway.
    const old = new Date('2020-01-01T00:00:00Z')
    utimesSync(join(box, 'src', 'b.txt'), old, old)
    expect(sh(box, baselineScript(box)).code).toBe(0)
    expect(existsSync(join(box, '.git', SNAPSHOT_INDEX))).toBe(true)

    chmodSync(join(box, 'src', 'b.txt'), 0o000)
    try {
      writeFileSync(join(box, 'a.txt'), 'changed\n')
      const out = pullFrom(box)
      expect(out.stderr).toBe('')
      expect(out.code).toBe(0)
      expect(out.patch.toString()).toContain('diff --git a/a.txt')
      expect(out.patch.toString()).not.toContain('b.txt')
    } finally {
      chmodSync(join(box, 'src', 'b.txt'), 0o644)
    }
  })

  test('a same-size edit right after a snapshot is not hidden by the cache', async () => {
    const root = gitRepo()
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    // The cache written, then the edit in the same second, then the next
    // snapshot's copy of the cache made in a later second.
    const nextSecond = () => new Promise((r) => setTimeout(r, 1000 - (Date.now() % 1000) + 20))
    await nextSecond()
    writeFileSync(join(box, 'a.txt'), 'six\n')
    expect(sh(box, baselineScript(box)).code).toBe(0)
    writeFileSync(join(box, 'a.txt'), 'two\n')
    await nextSecond()
    const out = pullFrom(box)
    expect(out.code).toBe(0)
    expect(out.patch.toString()).toContain('diff --git a/a.txt')
  })

  test('a damaged snapshot cache is rebuilt and the snapshot stays exact', () => {
    const root = gitRepo()
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(sh(box, baselineScript(box)).code).toBe(0)
    writeFileSync(join(box, '.git', SNAPSHOT_INDEX), 'not an index')
    writeFileSync(join(box, 'a.txt'), 'changed\n')
    rmSync(join(box, 'src', 'b.txt'))
    const out = pullFrom(box)
    expect(out.code).toBe(0)
    expect(applyPatch(root, out.patch).ok).toBe(true)
    expect(readFileSync(join(root, 'a.txt'), 'utf8')).toBe('changed\n')
    expect(existsSync(join(root, 'src', 'b.txt'))).toBe(false)
  })

  test('a cached snapshot follows the sync point: synced edits are not sent twice, later ones are', () => {
    const root = gitRepo()
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(sh(box, baselineScript(box)).code).toBe(0)

    writeFileSync(join(box, 'a.txt'), 'two\n')
    const first = pullFrom(box)
    expect(applyPatch(root, first.patch).ok).toBe(true)
    expect(sh(box, advanceScript(box, first.tree)).code).toBe(0)
    expect(pullFrom(box).patch.length).toBe(0)

    // A file that becomes ignored after being synced stays in the snapshot.
    writeFileSync(join(box, '.gitignore'), 'node_modules/\na.txt\n')
    writeFileSync(join(box, 'a.txt'), 'three\n')
    const second = pullFrom(box)
    expect(applyPatch(root, second.patch).ok).toBe(true)
    expect(readFileSync(join(root, 'a.txt'), 'utf8')).toBe('three\n')
  })

  test('a snapshot fails when listing the forced files fails, instead of leaving them out', () => {
    const root = gitRepo()
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(sh(box, baselineScript(box)).code).toBe(0)
    // A git whose ignored-file listing fails.
    const bin = scratch()
    const realGit = execFileSync('sh', ['-c', 'command -v git'], { encoding: 'utf8' }).trim()
    writeFileSync(
      join(bin, 'git'),
      `#!/bin/sh\ncase "$*" in *--ignored*) echo "index unreadable" >&2; exit 128;; esac\nexec ${realGit} "$@"\n`,
    )
    chmodSync(join(bin, 'git'), 0o755)
    const out = join(scratch(), 'pull')
    const r = spawnSync('sh', ['-c', pullScript(box, out)], {
      encoding: 'utf8',
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}` },
    })
    expect(r.status).toBe(4)
    expect(r.stderr).toContain('git ls-files failed')
  })

  test('a forced file in a repository with no commit yet is uploaded as staged', () => {
    const root = scratch()
    execFileSync('git', ['init', '-q', '-b', 'main', root])
    writeFileSync(join(root, '.gitignore'), 'secret/\n')
    mkdirSync(join(root, 'secret'))
    writeFileSync(join(root, 'secret', 'keep.txt'), 'kept\n')
    execFileSync('git', ['-C', root, 'add', '-f', 'secret/keep.txt'])
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(execFileSync('git', ['-C', box, 'ls-files'], { encoding: 'utf8' })).toContain('secret/keep.txt')
  })

  test('an ignored tracked file the agent replaced by a directory does not stop the snapshot', () => {
    const box = gitRepo()
    writeFileSync(join(box, '.gitignore'), 'gen*\n')
    writeFileSync(join(box, 'gen'), 'file\n')
    writeFileSync(join(box, 'gen kept\nname'), 'kept\n')
    symlinkSync('src', join(box, 'gen-link'))
    execFileSync('git', ['-C', box, 'add', '-A', '-f'])
    execFileSync('git', ['-C', box, 'commit', '-qm', 'gen'])
    // A submodule, ignored too: moves of its HEAD are still seen.
    const sub = join(box, 'gen-sub')
    const commitIn = () =>
      execFileSync('git', ['-C', sub, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'commit', '-q', '--allow-empty', '-m', 'x'])
    execFileSync('git', ['init', '-q', sub])
    commitIn()
    execFileSync('git', ['-C', box, 'add', '-f', 'gen-sub'], { stdio: 'ignore' })
    expect(sh(box, baselineScript(box)).code).toBe(0)

    rmSync(join(box, 'gen'))
    mkdirSync(join(box, 'gen'))
    writeFileSync(join(box, 'gen', 'inner'), 'ignored\n')
    writeFileSync(join(box, 'gen kept\nname'), 'kept, edited\n')
    writeFileSync(join(box, 'a.txt'), 'agent\n')
    commitIn()
    const out = pullFrom(box)
    expect(out.stderr).toBe('')
    expect(out.code).toBe(0)
    const names = execFileSync('git', ['-C', box, 'diff', '--name-status', 'refs/temps-run/baseline', out.tree]).toString()
    expect(names.trim().split('\n').sort()).toEqual(['D\tgen', 'M\t"gen kept\\nname"', 'M\ta.txt', 'M\tgen-sub'])
  })

  test("the agent's git diff settings do not change the patch that is sent", () => {
    const root = gitRepo()
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(sh(box, baselineScript(box)).code).toBe(0)
    writeFileSync(join(box, 'a.txt'), 'one\nagent\n')
    writeFileSync(join(box, 'src', 'b.txt'), 'two\nagent\n')
    const plain = pullFrom(box).patch.toString()
    for (const [key, value] of [
      ['diff.noprefix', 'true'],
      ['diff.mnemonicPrefix', 'true'],
      ['diff.context', '0'],
      ['diff.external', 'false'],
      ['color.ui', 'always'],
    ] as const) {
      execFileSync('git', ['-C', box, 'config', key, value])
      expect(pullFrom(box).patch.toString()).toBe(plain)
      execFileSync('git', ['-C', box, 'config', '--unset', key])
    }
    expect(applyPatch(root, Buffer.from(plain)).ok).toBe(true)
  })

  test('a synced file the agent starts ignoring is not deleted locally', () => {
    const root = gitRepo()
    writeFileSync(join(root, 'notes.txt'), 'mine\n')
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(sh(box, baselineScript(box)).code).toBe(0)

    writeFileSync(join(box, '.gitignore'), 'node_modules/\nnotes.txt\nforced.txt\n')
    let out = pullFrom(box)
    expect(out.code).toBe(0)
    expect(out.patch.toString()).not.toContain('diff --git a/notes.txt')
    expect(applyPatch(root, out.patch).ok).toBe(true)
    expect(sh(box, advanceScript(box, out.tree)).code).toBe(0)

    // Still followed: an edit comes back, and so does a deletion.
    writeFileSync(join(box, 'notes.txt'), 'mine\nedited\n')
    out = pullFrom(box)
    expect(applyPatch(root, out.patch).ok).toBe(true)
    expect(readFileSync(join(root, 'notes.txt'), 'utf8')).toBe('mine\nedited\n')
    expect(sh(box, advanceScript(box, out.tree)).code).toBe(0)

    // An ignored file the agent adds with `git add -f` comes back too.
    writeFileSync(join(box, 'forced.txt'), 'forced\n')
    execFileSync('git', ['-C', box, 'add', '-f', 'forced.txt'])
    rmSync(join(box, 'notes.txt'))
    out = pullFrom(box)
    expect(applyPatch(root, out.patch).ok).toBe(true)
    expect(readFileSync(join(root, 'forced.txt'), 'utf8')).toBe('forced\n')
    expect(existsSync(join(root, 'notes.txt'))).toBe(false)
  })

  test("brings the agent's edits, new files and deletions back, once", () => {
    const root = gitRepo()
    writeFileSync(join(root, 'a.txt'), 'local edit before upload\n')
    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)
    expect(sh(box, baselineScript(box)).code).toBe(0)

    // Nothing changed yet: an empty pull.
    let out = pullFrom(box)
    expect(out.code).toBe(0)
    expect(out.patch.length).toBe(0)

    // The agent edits, adds a binary file, deletes one, and even commits.
    writeFileSync(join(box, 'a.txt'), 'local edit before upload\nagent line\n')
    writeFileSync(join(box, 'logo.bin'), Buffer.from([0, 1, 2, 255, 0, 7]))
    rmSync(join(box, 'src', 'b.txt'))
    execFileSync('git', ['-C', box, '-c', 'user.email=a@example.test', '-c', 'user.name=A', 'commit', '-qam', 'agent'])

    out = pullFrom(box)
    expect(out.code).toBe(0)
    const { tree, patch } = out
    const applied = applyPatch(root, patch)
    expect(applied.ok).toBe(true)
    expect(readFileSync(join(root, 'a.txt'), 'utf8')).toBe('local edit before upload\nagent line\n')
    expect(readFileSync(join(root, 'logo.bin'))).toEqual(Buffer.from([0, 1, 2, 255, 0, 7]))
    expect(existsSync(join(root, 'src', 'b.txt'))).toBe(false)

    // After advancing, the same changes are not sent again.
    expect(sh(box, advanceScript(box, tree)).code).toBe(0)
    expect(pullFrom(box).patch.length).toBe(0)
  })

  test('a conflicting local edit keeps the patch instead of losing it', () => {
    const root = gitRepo()
    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)
    sh(box, baselineScript(box))
    writeFileSync(join(box, 'a.txt'), 'agent version\n')
    writeFileSync(join(root, 'a.txt'), 'someone edited this locally meanwhile\n')

    const { patch } = pullFrom(box)
    const applied = applyPatch(root, patch)
    expect(applied.ok).toBe(false)
    const saved = applied.message.match(/saved at (\S+);/)?.[1]
    expect(saved && readFileSync(saved).equals(patch)).toBe(true)
    expect(readFileSync(join(root, 'a.txt'), 'utf8')).toBe('someone edited this locally meanwhile\n')
    if (saved) rmSync(saved)
  })

  test('text that is not UTF-8 comes back byte for byte', () => {
    const root = gitRepo()
    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)
    sh(box, baselineScript(box))
    // Latin-1 "café\n": git treats it as text, so it is not base85-encoded in the patch.
    const latin1 = Buffer.from([0x63, 0x61, 0x66, 0xe9, 0x0a])
    writeFileSync(join(box, 'latin1.txt'), latin1)

    // The patch travels as files, never as (UTF-8 decoded) exec output.
    const { patch } = pullFrom(box)
    expect(applyPatch(root, patch).ok).toBe(true)
    expect(readFileSync(join(root, 'latin1.txt')).equals(latin1)).toBe(true)
  })

  test('a snapshot that cannot read a file fails instead of sending a partial patch', () => {
    if (process.getuid?.() === 0) return // root reads everything
    const root = gitRepo()
    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)
    sh(box, baselineScript(box))
    writeFileSync(join(box, 'secret.txt'), 'unreadable\n')
    chmodSync(join(box, 'secret.txt'), 0o000)
    try {
      const r = pullFrom(box)
      expect(r.code).toBe(4)
      expect(r.stderr).toContain('could not snapshot')
    } finally {
      chmodSync(join(box, 'secret.txt'), 0o600)
    }
  })

  test('a tracked symlink whose target is missing is still uploaded', () => {
    const root = gitRepo()
    symlinkSync('generated/out.js', join(root, 'link.js'))
    execFileSync('git', ['add', 'link.js'], { cwd: root })
    execFileSync('git', ['commit', '-qm', 'link'], { cwd: root })

    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)
    expect(lstatSync(join(box, 'link.js')).isSymbolicLink()).toBe(true)
    expect(readlinkSync(join(box, 'link.js'))).toBe('generated/out.js')
  })

  test('a repository with no commit yet can be uploaded and synced', () => {
    const root = scratch()
    execFileSync('git', ['init', '-q', '-b', 'main'], { cwd: root })
    writeFileSync(join(root, 'first.txt'), 'draft\n')

    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)
    expect(readFileSync(join(box, 'first.txt'), 'utf8')).toBe('draft\n')
    expect(execFileSync('git', ['symbolic-ref', '--short', 'HEAD'], { cwd: box, encoding: 'utf8' }).trim()).toBe('main')
    expect(sh(box, baselineScript(box)).code).toBe(0)

    writeFileSync(join(box, 'first.txt'), 'draft\nby the agent\n')
    const { patch } = pullFrom(box)
    expect(applyPatch(root, patch).ok).toBe(true)
    expect(readFileSync(join(root, 'first.txt'), 'utf8')).toBe('draft\nby the agent\n')
  })

  test('the sync point survives git gc even when it holds uncommitted work', () => {
    const root = gitRepo()
    writeFileSync(join(root, 'a.txt'), 'uncommitted local edit\n')
    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)
    expect(sh(box, baselineScript(box)).code).toBe(0)

    execFileSync('git', ['gc', '-q', '--prune=now'], { cwd: box })
    writeFileSync(join(box, 'a.txt'), 'uncommitted local edit\nagent\n')
    const out = pullFrom(box)
    expect(out.stderr).toBe('')
    expect(out.code).toBe(0)
    expect(applyPatch(root, out.patch).ok).toBe(true)
    expect(readFileSync(join(root, 'a.txt'), 'utf8')).toBe('uncommitted local edit\nagent\n')
  })

  test('each detached commit is its own workspace, and moving between them blocks the sync', () => {
    const root = gitRepo()
    writeFileSync(join(root, 'a.txt'), 'two\n')
    execFileSync('git', ['commit', '-qam', 'second'], { cwd: root })
    execFileSync('git', ['switch', '-q', '--detach', 'HEAD~1'], { cwd: root })
    const first = identifyWorkspace(root, 'u')
    expect(first.branch).toBeNull()
    expect(first.detachedAt).toMatch(/^[0-9a-f]{40}$/)
    expect(branchMismatch(first, 'sbx_1')).toBeNull()

    execFileSync('git', ['switch', '-q', '--detach', 'feature'], { cwd: root })
    const second = identifyWorkspace(root, 'u')
    expect(second.key).not.toBe(first.key)
    expect(branchMismatch(first, 'sbx_1')).toContain('now on a detached HEAD at')

    // A branch git allows to be named like a detached commit is another workspace.
    execFileSync('git', ['switch', '-q', '-c', `@${first.detachedAt}`, first.detachedAt as string], { cwd: root })
    expect(identifyWorkspace(root, 'u').key).not.toBe(first.key)
  })

  test('a checkout under a directory whose name holds %20 uploads its own history', () => {
    const parent = join(scratch(), 'test%20dir')
    mkdirSync(parent)
    const root = join(parent, 'repo')
    execFileSync('git', ['init', '-q', '-b', 'main', root])
    writeFileSync(join(root, 'a.txt'), 'one\n')
    execFileSync('git', ['-C', root, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'add', '-A'])
    execFileSync('git', ['-C', root, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'commit', '-qm', 'mine'])
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    expect(execFileSync('git', ['-C', box, 'log', '-1', '--format=%s'], { encoding: 'utf8' }).trim()).toBe('mine')
  })

  test('an edit to a file the agent marked assume-unchanged still syncs', () => {
    const root = gitRepo()
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(identifyWorkspace(root, 'u')), box)
    execFileSync('git', ['-C', box, 'update-index', '--assume-unchanged', 'a.txt'])
    expect(sh(box, baselineScript(box)).code).toBe(0)
    writeFileSync(join(box, 'a.txt'), 'one\nhidden edit\n')
    const out = pullFrom(box)
    expect(out.patch.toString()).toContain('+hidden edit')
  })

  test('marking a sandbox synced requires its git repository', () => {
    const plain = scratch()
    expect(sh(plain, baselineScript(plain)).code).toBe(0)
    const strict = sh(plain, baselineScript(plain, { requireGit: true }))
    expect(strict.code).toBe(3)
    expect(strict.stderr).toContain('no git repository')
  })

  test('changes are not applied once the checkout is on another branch', () => {
    const root = gitRepo()
    const ws = identifyWorkspace(root, 'u')
    expect(branchMismatch(ws, 'sbx_1')).toBeNull()
    execFileSync('git', ['switch', '-q', '-c', 'other'], { cwd: root })
    const why = branchMismatch(ws, 'sbx_1')
    expect(why).toContain('now on branch other')
    expect(why).toContain('holds work for branch feature')
    execFileSync('git', ['switch', '-q', 'feature'], { cwd: root })
    expect(branchMismatch(ws, 'sbx_1')).toBeNull()
  })

  test('pull refuses a sandbox that has no baseline', () => {
    const box = scratch()
    execFileSync('git', ['init', '-q'], { cwd: box })
    const r = pullFrom(box)
    expect(r.code).toBe(3)
    expect(r.stderr).toContain('no sync point')
  })

  test('a patch bigger than one piece arrives whole', () => {
    const root = gitRepo()
    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)
    sh(box, baselineScript(box))
    // Random bytes: git stores them as a binary literal, so the patch is
    // bigger than the file and spans several pieces.
    const big = randomBytes(PATCH_PART_BYTES + 1024 * 1024)
    writeFileSync(join(box, 'big.bin'), big)
    const out = join(scratch(), 'pull')
    const header = parsePullOutput(sh(box, pullScript(box, out)).stdout)
    expect(header.parts.length).toBeGreaterThan(1)
    const patch = Buffer.concat(header.parts.map((p) => readFileSync(join(out, p))))
    expect(patch.length).toBe(header.size)
    expect(applyPatch(root, patch).ok).toBe(true)
    expect(readFileSync(join(root, 'big.bin')).equals(big)).toBe(true)
  })

  test('parsePullOutput rejects output that does not start with a tree id', () => {
    expect(() => parsePullOutput('motd banner\ndiff --git')).toThrow(/unexpected output/)
  })
})

test('a checkout git cannot read is refused, not uploaded as a plain directory', () => {
  const root = gitRepo()
  writeFileSync(join(root, '.git', 'HEAD'), 'garbage\n')
  expect(() => identifyWorkspace(join(root, 'src'), 'u')).toThrow(`Could not read the git checkout at ${root}`)
  const plain = scratch()
  expect(identifyWorkspace(plain, 'u').isGit).toBe(false)
})

test('sanitizeRemoteUrl removes credentials and keeps everything else', () => {
  expect(sanitizeRemoteUrl('https://user:tok@host.test/o/r.git')).toBe('https://host.test/o/r.git')
  expect(sanitizeRemoteUrl('https://ghp_token@host.test/o/r.git')).toBe('https://host.test/o/r.git')
  expect(sanitizeRemoteUrl('https://host.test/o/r.git')).toBe('https://host.test/o/r.git')
  expect(sanitizeRemoteUrl('ssh://git@host.test/o/r.git')).toBe('ssh://git@host.test/o/r.git')
  expect(sanitizeRemoteUrl('ssh://git:pw@host.test/o/r.git')).toBe('ssh://git@host.test/o/r.git')
  expect(sanitizeRemoteUrl('git@host.test:o/r.git')).toBe('git@host.test:o/r.git')
  expect(sanitizeRemoteUrl('/srv/repos/r.git')).toBe('/srv/repos/r.git')
  expect(sanitizeRemoteUrl('https://us er:tok@[bad/o/r.git')).toBeNull()
})

test('a full upload piece fits both transports with room for the envelope', () => {
  const piece = Buffer.alloc(UPLOAD_CHUNK_BYTES, 0xab)
  const httpBody = JSON.stringify({
    path: '/home/temps/.cache/temps-run/upload/tree.0000',
    contents_b64: piece.toString('base64'),
    mode: 0o600,
  })
  // The Firecracker request carries the contents as hex inside a JSON frame.
  const vmFrame = JSON.stringify({ WriteFile: { path: '/home/temps/workspace/x', data_hex: piece.toString('hex') } })
  const room = 1024 * 1024
  expect(httpBody.length + room).toBeLessThan(UPLOAD_TRANSPORT_LIMIT_BYTES)
  expect(vmFrame.length + room).toBeLessThan(UPLOAD_TRANSPORT_LIMIT_BYTES)
})

test('writeAll keeps writing after a short write and fails when nothing is written', () => {
  const d = scratch()
  const file = join(d, 'out')
  const fd = openSync(file, 'w')
  try {
    // A disk that takes at most 3 bytes per write.
    writeAll(fd, Buffer.from('0123456789'), (f, b, off, len) => writeSync(f, b, off, Math.min(3, len)))
    expect(readFileSync(file, 'utf8')).toBe('0123456789')
    expect(() => writeAll(fd, Buffer.from('abc'), () => 0)).toThrow('0 of 3 bytes written')
  } finally {
    closeSync(fd)
  }
})

test('filePieces reads a file in pieces and never yields nothing', () => {
  const d = scratch()
  writeFileSync(join(d, 'ten'), Buffer.alloc(10, 7))
  writeFileSync(join(d, 'empty'), '')
  expect([...filePieces(join(d, 'ten'), 4)].map((b) => b.length)).toEqual([4, 4, 2])
  expect(Buffer.concat([...filePieces(join(d, 'ten'), 4)]).equals(Buffer.alloc(10, 7))).toBe(true)
  expect([...filePieces(join(d, 'empty'), 4)].map((b) => b.length)).toEqual([0])
})

describe('patch modes', () => {
  const patchInCheckout = (root: string, patch: string) => patchCheckoutState(root, patch) === 'after'

  test('a mode change counts as in the checkout only when the file has that mode', () => {
    const root = gitRepo()
    chmodSync(join(root, 'a.txt'), 0o755)
    const patch = join(scratch(), 'mode.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff']))
    expect(patchInCheckout(root, patch)).toBe(true)
    chmodSync(join(root, 'a.txt'), 0o644)
    expect(patchInCheckout(root, patch)).toBe(false)
  })

  test('a renamed file is checked for its mode under its new name', () => {
    const root = gitRepo()
    const body = Array.from({ length: 20 }, (_, i) => `line ${i}\n`).join('')
    writeFileSync(join(root, 'a.txt'), body)
    execFileSync('git', ['-C', root, 'commit', '-qam', 'longer'])
    execFileSync('git', ['-C', root, 'mv', 'a.txt', 'c.txt'])
    // Changed as well, so the rename carries a content id to check.
    writeFileSync(join(root, 'c.txt'), `${body}more\n`)
    chmodSync(join(root, 'c.txt'), 0o755)
    execFileSync('git', ['-C', root, 'add', 'c.txt'])
    const patch = join(scratch(), 'rename.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--cached', '-M', '--binary', '--full-index']))
    expect(readFileSync(patch, 'utf8')).toContain('rename to c.txt')
    expect(patchInCheckout(root, patch)).toBe(true)
    chmodSync(join(root, 'c.txt'), 0o644)
    expect(patchInCheckout(root, patch)).toBe(false)
  })

  test('names git quotes in a patch are checked as the files they name', () => {
    const root = gitRepo()
    const name = '"quoted name"'
    writeFileSync(join(root, name), 'x\n')
    chmodSync(join(root, name), 0o755)
    execFileSync('git', ['-C', root, 'add', name])
    const patch = join(scratch(), 'quoted.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--cached', '--binary', '--full-index']))
    expect(readFileSync(patch, 'utf8')).toContain('new file mode 100755')
    expect(patchInCheckout(root, patch)).toBe(true)
    chmodSync(join(root, name), 0o644)
    expect(patchInCheckout(root, patch)).toBe(false)
  })

  test('a patch creating more files than fit in a pipe buffer is checked without buffering it', () => {
    const root = gitRepo()
    const dir = join(root, 'generated-files-with-a-fairly-long-directory-name')
    mkdirSync(dir)
    const lines: string[] = []
    for (let i = 0; i < 20000; i++) {
      const name = `generated-files-with-a-fairly-long-directory-name/file-number-${i}.txt`
      writeFileSync(join(root, name), '')
      lines.push(`diff --git a/${name} b/${name}`, 'new file mode 100644', 'index 0000000000000000000000000000000000000000..e69de29bb2d1d6434b8b29ae775ad8c2e48c5391', '')
    }
    const patch = join(scratch(), 'many.patch')
    writeFileSync(patch, lines.join('\n'))
    expect(statSync(patch).size).toBeGreaterThan(4 * 1024 * 1024)
    expect(patchInCheckout(root, patch)).toBe(true)
  })

  test('a patch that applies both ways counts as applied only when the checkout holds its result', () => {
    const root = gitRepo()
    const same = Array.from({ length: 20 }, () => 'same\n').join('')
    writeFileSync(join(root, 'r.txt'), same)
    execFileSync('git', ['-C', root, 'add', 'r.txt'])
    execFileSync('git', ['-C', root, 'commit', '-qm', 'r'])
    writeFileSync(join(root, 'r.txt'), same.slice('same\n'.length))
    const patch = join(scratch(), 'repeat.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--binary', '--full-index']))
    expect(patchInCheckout(root, patch)).toBe(true)
    // Not applied, yet git's reverse check passes on the original file.
    writeFileSync(join(root, 'r.txt'), same)
    expect(spawnSync('git', ['apply', '--reverse', '--check', patch], { cwd: root }).status).toBe(0)
    expect(patchInCheckout(root, patch)).toBe(false)
  })

  test('only the owner execute bit makes a file executable', () => {
    const root = gitRepo()
    chmodSync(join(root, 'a.txt'), 0o755)
    const patch = join(scratch(), 'mode.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff']))
    chmodSync(join(root, 'a.txt'), 0o655)
    expect(patchInCheckout(root, patch)).toBe(false)
  })

  test('a patch with a very long line is read with bounded memory', () => {
    const root = gitRepo()
    writeFileSync(join(root, 'min.js'), `${'x'.repeat(8 * 1024 * 1024)}\n`)
    execFileSync('git', ['-C', root, 'add', 'min.js'])
    const patch = join(scratch(), 'long.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--cached', '--binary', '--full-index'], { maxBuffer: 64 * 1024 * 1024 }))
    expect(patchInCheckout(root, patch)).toBe(true)
    writeFileSync(join(root, 'min.js'), 'changed\n')
    expect(patchInCheckout(root, patch)).toBe(false)
  })

  test('a deleted file counts as applied only once it is gone', () => {
    const root = gitRepo()
    rmSync(join(root, 'a.txt'))
    const patch = join(scratch(), 'delete.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--binary', '--full-index']))
    expect(patchInCheckout(root, patch)).toBe(true)
    writeFileSync(join(root, 'a.txt'), 'one\n')
    expect(patchInCheckout(root, patch)).toBe(false)
  })

  test('a checkout is before a patch, after it, or neither when it has local edits too', () => {
    const root = gitRepo()
    const lines = Array.from({ length: 30 }, (_, i) => `line ${i}\n`)
    writeFileSync(join(root, 'r.txt'), lines.join(''))
    execFileSync('git', ['-C', root, 'add', 'r.txt'])
    execFileSync('git', ['-C', root, 'commit', '-qm', 'r'])
    const changed = [...lines]
    changed[0] = 'changed 0\n'
    writeFileSync(join(root, 'r.txt'), changed.join(''))
    const patch = join(scratch(), 'p.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--binary', '--full-index']))
    expect(patchCheckoutState(root, patch)).toBe('after')
    writeFileSync(join(root, 'r.txt'), lines.join(''))
    expect(patchCheckoutState(root, patch)).toBe('before')
    // Applied over a local edit far from the hunk: neither side matches.
    const edited = [...changed]
    edited[29] = 'local 29\n'
    writeFileSync(join(root, 'r.txt'), edited.join(''))
    expect(patchCheckoutState(root, patch)).toBe('neither')
  })

  test('a file replaced by a symlink is judged on its final state', () => {
    const root = gitRepo()
    rmSync(join(root, 'a.txt'))
    symlinkSync('src/b.txt', join(root, 'a.txt'))
    const patch = join(scratch(), 'type.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--binary', '--full-index']))
    expect(readFileSync(patch, 'utf8')).toContain('deleted file mode 100644')
    expect(patchCheckoutState(root, patch)).toBe('after')
    rmSync(join(root, 'a.txt'))
    writeFileSync(join(root, 'a.txt'), 'one\n')
    expect(patchCheckoutState(root, patch)).toBe('before')
  })

  test('a pure rename, which names no content, is never taken as applied', () => {
    const root = gitRepo()
    execFileSync('git', ['-C', root, 'mv', 'a.txt', 'moved.txt'])
    const patch = join(scratch(), 'mv.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--cached', '-M', '--binary', '--full-index']))
    expect(readFileSync(patch, 'utf8')).toContain('rename from a.txt')
    // Even when it was: an unrelated file at the target would look the same.
    expect(patchCheckoutState(root, patch)).toBe('neither')
    execFileSync('git', ['-C', root, 'mv', 'moved.txt', 'a.txt'])
    expect(patchCheckoutState(root, patch)).toBe('before')
  })

  test('a rename in a sync patch is a deletion and a creation, both checked', () => {
    const root = gitRepo()
    execFileSync('git', ['-C', root, 'mv', 'a.txt', 'moved.txt'])
    const patch = join(scratch(), 'mv.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--cached', '--no-renames', '--binary', '--full-index']))
    expect(patchCheckoutState(root, patch)).toBe('after')
    writeFileSync(join(root, 'moved.txt'), 'unrelated\n')
    expect(patchCheckoutState(root, patch)).toBe('neither')
    rmSync(join(root, 'moved.txt'))
    writeFileSync(join(root, 'a.txt'), 'one\n')
    expect(patchCheckoutState(root, patch)).toBe('before')
  })

  test('sync patches are made without rename detection', () => {
    expect(pullScript('/w', '/o')).toContain('--no-renames')
  })

  test('a file replaced by a directory of files is judged on its final state', () => {
    const root = gitRepo()
    rmSync(join(root, 'a.txt'))
    mkdirSync(join(root, 'a.txt'))
    writeFileSync(join(root, 'a.txt', 'inner.txt'), 'inner\n')
    execFileSync('git', ['-C', root, 'add', '-A'])
    const patch = join(scratch(), 'dir.patch')
    writeFileSync(patch, execFileSync('git', ['-C', root, 'diff', '--cached', '--binary', '--full-index']))
    expect(patchCheckoutState(root, patch)).toBe('after')
    rmSync(join(root, 'a.txt'), { recursive: true })
    writeFileSync(join(root, 'a.txt'), 'one\n')
    expect(patchCheckoutState(root, patch)).toBe('before')
  })

  test('git-quoted paths are turned back into their bytes', () => {
    expect(unquoteGitPath('plain name.txt').toString()).toBe('plain name.txt')
    expect(unquoteGitPath('"tab\\there"').toString()).toBe('tab\there')
    expect(unquoteGitPath('"q\\"uote"').toString()).toBe('q"uote')
    expect(unquoteGitPath('"caf\\303\\251"').toString('utf8')).toBe('café')
    expect(unquoteGitPath('"x\\377"')).toEqual(Buffer.from([0x78, 0xff]))
  })
})

describe('syncOnce', () => {
  /** A local directory standing in for the sandbox. */
  function setup(
    opts: {
      failAdvance?: () => boolean
      throwAdvance?: () => boolean
      tamper?: (piece: Buffer) => Buffer
      superseded?: () => string | null
      quiet?: boolean
      signal?: AbortSignal
      /** Called on each piece read (lets a test act mid-transfer). */
      onRead?: () => void
      /** The local checkout (default: a new small repository). */
      root?: string
    } = {},
  ) {
    const root = opts.root ?? gitRepo()
    const ws = identifyWorkspace(root, 'u')
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(buildUploadBundle(ws), box)
    expect(sh(box, baselineScript(box)).code).toBe(0)
    const ops: SandboxOps = {
      exec: async (script) => {
        if (script.includes('commit-tree') && opts.throwAdvance?.()) {
          throw new Error('request timed out after 120s')
        }
        if (script.includes('commit-tree') && opts.failAdvance?.()) {
          return { exit_code: 6, stdout: '', stderr: 'could not record the sync point (disk full)' }
        }
        const r = sh('/', script)
        return { exit_code: r.code, stdout: r.stdout, stderr: r.stderr }
      },
      readFile: async (path) => {
        opts.onRead?.()
        return opts.tamper ? opts.tamper(readFileSync(path)) : readFileSync(path)
      },
    }
    const logs: string[] = []
    const pendingFile = join(scratch(), 'pending', 'sbx_test.tree')
    const outDir = join(scratch(), 'pull')
    const sync = () =>
      syncOnce(ops, {
        ws,
        sandboxId: 'sbx_test',
        workDir: box,
        quiet: opts.quiet ?? false,
        log: (m) => logs.push(m),
        pendingFile,
        outDir,
        superseded: opts.superseded,
        signal: opts.signal,
      })
    return { root, box, sync, logs, pendingFile }
  }

  test('a sync cancelled while it transfers applies nothing and leaves the change for later', async () => {
    const cancel = new AbortController()
    const t = setup({ signal: cancel.signal, onRead: () => cancel.abort() })
    writeFileSync(join(t.box, 'a.txt'), 'one\nagent\n')
    expect(await t.sync()).toBe(false)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\n')
    expect(t.logs.join('\n')).toContain('cancelled before applying anything')
    // Not lost: the sync point did not move, so the next pull still has it.
    expect(existsSync(t.pendingFile)).toBe(false)
    expect(pullFrom(t.box).patch.toString()).toContain('diff --git a/a.txt')
  })

  test('applies the changes, then has nothing left to apply', async () => {
    const t = setup()
    writeFileSync(join(t.box, 'a.txt'), 'one\nagent\n')
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nagent\n')
    expect(await t.sync()).toBe(true)
    expect(t.logs.at(-1)).toContain('No changes')
  })

  test('a sync point that could not be recorded is recorded first next time, and nothing is applied twice', async () => {
    let failing = true
    const t = setup({ failAdvance: () => failing })
    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\n')
    expect(await t.sync()).toBe(false)
    expect(t.logs.join('\n')).toContain('could not be recorded')
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nfirst\n')

    // Still failing: nothing new is pulled, so nothing is applied twice.
    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\nsecond\n')
    expect(await t.sync()).toBe(false)
    expect(t.logs.at(-1)).toContain('not syncing yet')
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nfirst\n')

    failing = false
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nfirst\nsecond\n')
  })

  test('a sync point request that throws keeps the pending sync point', async () => {
    let throwing = true
    const t = setup({ throwAdvance: () => throwing })
    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\n')
    expect(await t.sync()).toBe(false)
    expect(t.logs.join('\n')).toContain('timed out')

    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\nsecond\n')
    await t.sync().catch(() => false)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nfirst\n')

    throwing = false
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nfirst\nsecond\n')
  })

  /** What a sync stopped right after recording its apply leaves behind. */
  function leaveApplying(t: ReturnType<typeof setup>, apply: boolean): void {
    const pulled = pullFrom(t.box)
    const rec = applyingFiles(t.pendingFile)
    mkdirSync(dirname(t.pendingFile), { recursive: true })
    writeFileSync(rec.patch, pulled.patch)
    writeFileSync(rec.tree, `${pulled.tree}\n`)
    if (apply) execFileSync('git', ['-C', t.root, 'apply', '--binary', rec.patch])
  }

  test('a sync stopped after applying is recorded as synced, and later changes apply on top', async () => {
    const t = setup()
    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\n')
    // Applied, but the sync point was never saved as pending.
    leaveApplying(t, true)
    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\nsecond\n')
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nfirst\nsecond\n')
    const rec = applyingFiles(t.pendingFile)
    expect(existsSync(rec.tree) || existsSync(rec.patch) || existsSync(t.pendingFile)).toBe(false)
  })

  test('a sync stopped before its patch reached the checkout drops its record and applies the changes', async () => {
    const t = setup()
    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\n')
    leaveApplying(t, false)
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nfirst\n')
    const rec = applyingFiles(t.pendingFile)
    expect(existsSync(rec.tree) || existsSync(rec.patch)).toBe(false)
  })

  test('an interrupted apply is left alone while the checkout is on another branch', async () => {
    const t = setup()
    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\n')
    leaveApplying(t, true)
    execFileSync('git', ['-C', t.root, 'stash', '-q'])
    execFileSync('git', ['-C', t.root, 'checkout', '-q', '-b', 'elsewhere'])
    expect(await t.sync()).toBe(false)
    expect(t.logs.join('\n')).toContain('not syncing sbx_test yet')
    expect(existsSync(applyingFiles(t.pendingFile).tree)).toBe(true)

    execFileSync('git', ['-C', t.root, 'checkout', '-q', 'feature'])
    execFileSync('git', ['-C', t.root, 'stash', 'pop', '-q'])
    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\nsecond\n')
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nfirst\nsecond\n')
  })

  test('an interrupted apply that git cannot check is kept for the next sync', async () => {
    const t = setup()
    writeFileSync(join(t.box, 'a.txt'), 'one\nfirst\n')
    leaveApplying(t, false)
    // Not a patch at all: git fails outright instead of saying it does not apply.
    writeFileSync(applyingFiles(t.pendingFile).patch, 'not a patch\n')
    expect(await t.sync()).toBe(false)
    expect(t.logs.join('\n')).toContain('could not check whether the last interrupted sync was applied')
    expect(existsSync(applyingFiles(t.pendingFile).tree)).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\n')
  })

  test('an interrupted sync that only made a file executable is applied, not taken as done', async () => {
    const t = setup()
    chmodSync(join(t.box, 'a.txt'), 0o755)
    // Recorded but never applied: git's reverse check passes on content alone.
    leaveApplying(t, false)
    expect(await t.sync()).toBe(true)
    expect(statSync(join(t.root, 'a.txt')).mode & 0o111).not.toBe(0)
  })

  test('an interrupted sync whose patch also applies in reverse is applied, not taken as done', async () => {
    const t = setup()
    const same = Array.from({ length: 20 }, () => 'same\n').join('')
    for (const dir of [t.root, t.box]) writeFileSync(join(dir, 'r.txt'), same)
    execFileSync('git', ['-C', t.root, 'add', 'r.txt'])
    execFileSync('git', ['-C', t.root, 'commit', '-qm', 'r'])
    expect(sh(t.box, baselineScript(t.box)).code).toBe(0)
    writeFileSync(join(t.box, 'r.txt'), same.slice('same\n'.length))
    leaveApplying(t, false)
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'r.txt'), 'utf8')).toBe(same.slice('same\n'.length))
  })

  test('an interrupted sync whose files have local edits as well stops for the user instead of guessing', async () => {
    const t = setup()
    const lines = Array.from({ length: 30 }, (_, i) => `line ${i}\n`)
    for (const dir of [t.root, t.box]) writeFileSync(join(dir, 'r.txt'), lines.join(''))
    execFileSync('git', ['-C', t.root, 'add', 'r.txt'])
    execFileSync('git', ['-C', t.root, 'commit', '-qm', 'r'])
    expect(sh(t.box, baselineScript(t.box)).code).toBe(0)
    const changed = [...lines]
    changed[0] = 'agent 0\n'
    writeFileSync(join(t.box, 'r.txt'), changed.join(''))
    // A local edit far from the change, then the patch applied over it.
    const local = [...lines]
    local[29] = 'local 29\n'
    writeFileSync(join(t.root, 'r.txt'), local.join(''))
    leaveApplying(t, true)
    expect(await t.sync()).toBe(false)
    expect(t.logs.join('\n')).toContain('--mark-synced')
    expect(existsSync(applyingFiles(t.pendingFile).tree)).toBe(true)
    // Nothing applied twice.
    const now = readFileSync(join(t.root, 'r.txt'), 'utf8')
    expect(now.split('agent 0').length).toBe(2)
    expect(now).toContain('local 29')
  })

  test('a chmod made locally after an interrupted chmod-only sync loses neither side', async () => {
    const t = setup()
    chmodSync(join(t.box, 'a.txt'), 0o755)
    leaveApplying(t, false)
    // The user edits the file and makes it executable on their own: all the
    // patch would change is there, so settling it as applied is right.
    writeFileSync(join(t.root, 'a.txt'), 'one\nlocal\n')
    chmodSync(join(t.root, 'a.txt'), 0o755)
    writeFileSync(join(t.box, 'later.txt'), 'later\n')
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nlocal\n')
    expect(statSync(join(t.root, 'a.txt')).mode & 0o100).not.toBe(0)
    expect(readFileSync(join(t.root, 'later.txt'), 'utf8')).toBe('later\n')
  })

  test.skipIf(process.getuid?.() === 0)('a sync git stops halfway through keeps its record until the checkout is whole', async () => {
    const t = setup()
    writeFileSync(join(t.box, 'a.txt'), 'one\nagent\n')
    writeFileSync(join(t.box, 'src', 'b.txt'), 'two\nagent\n')
    const rec = applyingFiles(t.pendingFile)
    // Passes git's check, then cannot be written.
    chmodSync(join(t.root, 'src'), 0o555)
    try {
      expect(await t.sync()).toBe(false)
      expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nagent\n')
      expect(readFileSync(join(t.root, 'src', 'b.txt'), 'utf8')).toBe('two\n')
      expect(t.logs.join('\n')).toContain('stopped partway')
      expect(existsSync(rec.tree) && existsSync(rec.patch)).toBe(true)
      expect(await t.sync()).toBe(false)
      expect(t.logs.at(-1)).toContain('--mark-synced')
    } finally {
      chmodSync(join(t.root, 'src'), 0o755)
    }
    // Undone by hand: the same changes come again, whole.
    writeFileSync(join(t.root, 'a.txt'), 'one\n')
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'src', 'b.txt'), 'utf8')).toBe('two\nagent\n')
    expect(existsSync(rec.tree) || existsSync(rec.patch)).toBe(false)
  })

  test('a patch that does not apply leaves no apply record behind', async () => {
    const t = setup()
    writeFileSync(join(t.box, 'a.txt'), 'one\nagent\n')
    writeFileSync(join(t.root, 'a.txt'), 'local edit\n')
    expect(await t.sync()).toBe(false)
    const rec = applyingFiles(t.pendingFile)
    expect(existsSync(rec.tree) || existsSync(rec.patch) || existsSync(t.pendingFile)).toBe(false)
  })

  test('a replaced sandbox does not apply its changes automatically', async () => {
    const t = setup({ superseded: () => 'sbx_newer' })
    writeFileSync(join(t.box, 'a.txt'), 'one\nagent\n')
    expect(await t.sync()).toBe(false)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\n')
    expect(t.logs.join('\n')).toContain('sbx_newer replaced it')
    expect(t.logs.join('\n')).toContain('temps sandbox pull --sandbox sbx_test')
  })

  test('a periodic sync stuck on one conflict keeps one saved patch and says it once', async () => {
    const t = setup({ quiet: true })
    writeFileSync(join(t.box, 'a.txt'), 'one\nagent\n')
    writeFileSync(join(t.root, 'a.txt'), 'local edit\n')
    for (let i = 0; i < 3; i++) expect(await t.sync()).toBe(false)
    const saved = t.pendingFile.replace(/\.tree$/, '.conflict.patch')
    expect(readFileSync(saved, 'utf8')).toContain('+agent')
    expect(lstatSync(saved).mode & 0o777).toBe(0o600)
    expect(lstatSync(dirname(saved)).mode & 0o777).toBe(0o700)
    expect(t.logs.filter((l) => l.includes('Could not apply')).length).toBe(1)

    // The sandbox moves on: the saved copy is replaced, not added to.
    writeFileSync(join(t.box, 'a.txt'), 'one\nagent\nmore\n')
    expect(await t.sync()).toBe(false)
    expect(readFileSync(saved, 'utf8')).toContain('+more')
    expect(t.logs.filter((l) => l.includes('Could not apply')).length).toBe(2)
    expect(readdirSync(dirname(saved)).filter((f) => f.endsWith('.patch'))).toEqual([basename(saved)])
  })

  test('a conflict resolved by hand lets syncing resume', async () => {
    const t = setup()
    writeFileSync(join(t.box, 'a.txt'), 'one\nagent\n')
    writeFileSync(join(t.root, 'a.txt'), 'local edit\n')
    expect(await t.sync()).toBe(false)
    expect(t.logs.at(-1)).toContain('--mark-synced')

    // The user takes the sandbox's version.
    writeFileSync(join(t.root, 'a.txt'), 'one\nagent\n')
    expect(await t.sync()).toBe(true)
    expect(t.logs.at(-1)).toContain('already in the checkout')
    expect(existsSync(t.pendingFile.replace(/\.tree$/, '.conflict.patch'))).toBe(false)

    // Later agent edits sync as usual.
    writeFileSync(join(t.box, 'a.txt'), 'one\nagent\nlater\n')
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\nagent\nlater\n')
  })

  test('a patch applied by hand is not applied again, even when its lines repeat', async () => {
    const t = setup()
    const same = 'same\n'.repeat(20)
    for (const dir of [t.root, t.box]) writeFileSync(join(dir, 'r.txt'), same)
    expect(sh(t.box, baselineScript(t.box)).code).toBe(0)
    writeFileSync(join(t.box, 'r.txt'), 'same\n'.repeat(19))
    writeFileSync(join(t.box, 'a.txt'), 'agent\n')
    writeFileSync(join(t.root, 'a.txt'), 'local\n')
    expect(await t.sync()).toBe(false)
    // The user drops the local edit and applies the saved patch.
    writeFileSync(join(t.root, 'a.txt'), 'one\n')
    execFileSync('git', ['-C', t.root, 'apply', conflictPatchFile(t.pendingFile)])
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'r.txt'), 'utf8')).toBe('same\n'.repeat(19))
    // One change only, so nothing else in the patch stops a second apply.
    writeFileSync(join(t.box, 'r.txt'), 'same\n'.repeat(18))
    writeFileSync(join(t.root, 'r.txt'), 'same\n'.repeat(18))
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'r.txt'), 'utf8')).toBe('same\n'.repeat(18))
  })

  test('a submodule the agent moved is reported and not recorded as synced until the checkout has it', async () => {
    const t = setup()
    const g = (dir: string, ...args: string[]) =>
      execFileSync('git', ['-C', dir, '-c', 'user.email=d@example.test', '-c', 'user.name=D', ...args], {
        encoding: 'utf8',
        stdio: ['ignore', 'pipe', 'ignore'],
      }).trim()
    // The same submodule, on the same commit, on both sides.
    const lib = join(t.root, 'lib')
    execFileSync('git', ['init', '-q', '-b', 'main', lib])
    g(lib, 'commit', '-q', '--allow-empty', '-m', 'one')
    cpSync(lib, join(t.box, 'lib'), { recursive: true })
    g(t.root, 'add', 'lib')
    expect(sh(t.box, baselineScript(t.box)).code).toBe(0)
    const baseline = g(t.box, 'rev-parse', 'refs/temps-run/baseline')

    // The agent commits in it, and edits a file next to it.
    g(join(t.box, 'lib'), 'commit', '-q', '--allow-empty', '-m', 'two')
    writeFileSync(join(t.box, 'a.txt'), 'agent\n')
    expect(await t.sync()).toBe(false)
    expect(t.logs.join('\n')).toContain('submodule')
    expect(t.logs.join('\n')).toContain('"lib"')
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\n')
    expect(g(t.box, 'rev-parse', 'refs/temps-run/baseline')).toBe(baseline)
    expect(existsSync(applyingFiles(t.pendingFile).tree)).toBe(false)

    // Bringing over the rest by hand is not enough while the commit is missing.
    writeFileSync(join(t.root, 'a.txt'), 'agent\n')
    expect(await t.sync()).toBe(false)
    expect(g(t.box, 'rev-parse', 'refs/temps-run/baseline')).toBe(baseline)
    g(lib, 'fetch', '-q', join(t.box, 'lib'), 'main')
    g(lib, 'reset', '-q', '--hard', 'FETCH_HEAD')
    expect(await t.sync()).toBe(true)
    expect(g(t.box, 'rev-parse', 'refs/temps-run/baseline')).not.toBe(baseline)
    // Back to normal: later edits sync.
    writeFileSync(join(t.box, 'a.txt'), 'agent again\n')
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('agent again\n')
  })

  test('a repository the agent cloned into the workspace, or a submodule it removed, is not lost silently', async () => {
    const t = setup()
    const clone = join(t.box, 'vendor', 'tool')
    execFileSync('git', ['init', '-q', clone])
    execFileSync('git', ['-C', clone, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'commit', '-q', '--allow-empty', '-m', 'x'])
    writeFileSync(join(t.box, 'a.txt'), 'agent\n')
    expect(await t.sync()).toBe(false)
    expect(t.logs.join('\n')).toContain('"vendor/tool"')
    expect(existsSync(join(t.root, 'vendor'))).toBe(false)
    // Ignored in the sandbox, as the message advises: the rest syncs.
    writeFileSync(join(t.box, '.gitignore'), 'node_modules/\nvendor/\n')
    expect(await t.sync()).toBe(true)
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('agent\n')

    // Recorded as a submodule on both sides, then removed by the agent.
    for (const dir of [t.root, t.box]) {
      cpSync(clone, join(dir, 'sub'), { recursive: true })
      execFileSync('git', ['-C', dir, 'add', 'sub'], { stdio: 'ignore' })
    }
    expect(sh(t.box, baselineScript(t.box)).code).toBe(0)
    rmSync(join(t.box, 'sub'), { recursive: true })
    expect(await t.sync()).toBe(false)
    expect(t.logs.at(-1)).toContain('"sub"')
    rmSync(join(t.root, 'sub'), { recursive: true })
    expect(await t.sync()).toBe(true)
  })

  describe('a submodule that is not checked out in the sandbox, as every upload leaves it', () => {
    const g = (dir: string, ...args: string[]) =>
      execFileSync(
        'git',
        ['-C', dir, '-c', 'user.email=d@example.test', '-c', 'user.name=D', '-c', 'protocol.file.allow=always', ...args],
        { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] },
      ).trim()
    const gitlink = (dir: string, rel = 'lib') =>
      /^160000 ([0-9a-f]+) /.exec(g(dir, 'ls-files', '--stage', '--', rel))?.[1] ?? null

    /**
     * A sandbox seeded from a checkout with submodule `lib`, whose upstream
     * has moved on: on `next`, `lib` is on a new commit; on `without`, it is
     * gone; on `more`, there is a second one, `extra`. Every branch changes
     * `a.txt` too. `init` checks the submodule out locally.
     */
    function withSubmodule(init: boolean) {
      const lib = join(scratch(), 'lib')
      execFileSync('git', ['init', '-q', '-b', 'main', lib])
      writeFileSync(join(lib, 'l.txt'), '1\n')
      g(lib, 'add', '.')
      g(lib, 'commit', '-q', '-m', 'one')
      const one = g(lib, 'rev-parse', 'HEAD')
      g(lib, 'commit', '-q', '--allow-empty', '-m', 'two')
      const two = g(lib, 'rev-parse', 'HEAD')

      const upstream = join(scratch(), 'upstream')
      execFileSync('git', ['init', '-q', '-b', 'main', upstream])
      writeFileSync(join(upstream, 'a.txt'), 'one\n')
      g(upstream, 'submodule', '--quiet', 'add', lib, 'lib')
      g(join(upstream, 'lib'), 'checkout', '-q', one)
      g(upstream, 'add', '.')
      g(upstream, 'commit', '-q', '-m', 'init')
      const branch = (name: string, change: () => void) => {
        g(upstream, 'checkout', '-q', '-b', name, 'main')
        change()
        writeFileSync(join(upstream, 'a.txt'), `${name}\n`)
        g(upstream, 'add', 'a.txt')
        g(upstream, 'commit', '-q', '-m', name)
      }
      branch('next', () => g(upstream, 'update-index', '--cacheinfo', `160000,${two},lib`))
      branch('without', () => g(upstream, 'rm', '-q', '--cached', 'lib'))
      branch('more', () => g(upstream, 'update-index', '--add', '--cacheinfo', `160000,${one},extra`))

      const root = join(scratch(), 'checkout')
      execFileSync('git', ['clone', '-q', '-b', 'main', upstream, root], { stdio: 'ignore' })
      if (init) g(root, 'submodule', '--quiet', 'update', '--init')
      const t = setup({ root })
      expect(readdirSync(join(t.box, 'lib'))).toEqual([])
      expect(gitlink(t.box)).toBe(one)
      const baseline = () => g(t.box, 'rev-parse', 'refs/temps-run/baseline')
      const checkout = (name: string) => {
        g(t.box, 'fetch', '-q', upstream, name)
        g(t.box, 'checkout', '-q', '-f', 'FETCH_HEAD')
      }
      return { ...t, one, two, baseline, checkout }
    }

    test('an unchanged one does not stop a sync', async () => {
      const t = withSubmodule(true)
      writeFileSync(join(t.box, 'a.txt'), 'agent\n')
      expect(await t.sync()).toBe(true)
      expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('agent\n')
      expect(await t.sync()).toBe(true)
      expect(t.logs.at(-1)).toContain('No changes in the sandbox')
      expect(gitlink(t.root)).toBe(t.one)
    })

    test('one moved by checking out another commit is reported until the checkout has it', async () => {
      const t = withSubmodule(true)
      const before = t.baseline()
      t.checkout('next')
      // The premise: git sees nothing to stage in the empty directory.
      expect(readdirSync(join(t.box, 'lib'))).toEqual([])
      expect(gitlink(t.box)).toBe(t.two)
      expect(await t.sync()).toBe(false)
      expect(t.logs.at(-1)).toContain('"lib"')
      expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\n')
      expect(t.baseline()).toBe(before)

      g(join(t.root, 'lib'), 'checkout', '-q', t.two)
      writeFileSync(join(t.root, 'a.txt'), 'next\n')
      expect(await t.sync()).toBe(true)
      expect(t.baseline()).not.toBe(before)
      expect(await t.sync()).toBe(true)
      expect(t.logs.at(-1)).toContain('No changes in the sandbox')
    })

    test('one added or removed by checking out another commit is reported', async () => {
      for (const [name, rel] of [
        ['more', 'extra'],
        ['without', 'lib'],
      ] as const) {
        const t = withSubmodule(true)
        const before = t.baseline()
        t.checkout(name)
        expect(await t.sync()).toBe(false)
        expect(t.logs.at(-1)).toContain(`"${rel}"`)
        expect(t.baseline()).toBe(before)
      }
      // Removed from the index only: its empty directory is still there.
      const t = withSubmodule(true)
      g(t.box, 'rm', '-q', '--cached', 'lib')
      expect(existsSync(join(t.box, 'lib'))).toBe(true)
      expect(await t.sync()).toBe(false)
      expect(t.logs.at(-1)).toContain('"lib"')
    })

    test('one removed in the sandbox is not taken as removed from a checkout that never had it checked out', async () => {
      const t = withSubmodule(false)
      const before = t.baseline()
      expect(readdirSync(join(t.root, 'lib'))).toEqual([])
      rmSync(join(t.box, 'lib'), { recursive: true })
      expect(await t.sync()).toBe(false)
      expect(t.logs.at(-1)).toContain('"lib"')
      expect(t.baseline()).toBe(before)
      expect(gitlink(t.root)).toBe(t.one)

      // Removed here as well, with its empty directory left behind.
      g(t.root, 'rm', '-q', '--cached', 'lib')
      mkdirSync(join(t.root, 'lib'), { recursive: true })
      expect(await t.sync()).toBe(true)
      expect(t.baseline()).not.toBe(before)
    })

    test("the sandbox's git settings cannot hide a moved one", async () => {
      for (const [key, value] of [
        ['diff.submodule', 'log'],
        ['diff.ignoreSubmodules', 'all'],
      ] as const) {
        const t = withSubmodule(true)
        t.checkout('next')
        g(t.box, 'config', key, value)
        expect(await t.sync()).toBe(false)
        expect(t.logs.at(-1)).toContain('"lib"')
      }
    })

    test('during a merge conflict the snapshot still works, on the side the agent had', async () => {
      const t = withSubmodule(true)
      g(t.box, 'update-index', '--force-remove', 'lib')
      const stages = [1, 2, 3].map((n) => `160000 ${n === 3 ? t.two : t.one} ${n}\tlib\n`).join('')
      execFileSync('git', ['-C', t.box, 'update-index', '--index-info'], { input: stages })
      writeFileSync(join(t.box, 'a.txt'), 'agent\n')
      expect(await t.sync()).toBe(true)
      expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('agent\n')
    })
  })

  test('a truncated piece is refused and nothing is applied', async () => {
    const t = setup({ tamper: (b) => b.subarray(0, b.length - 1) })
    writeFileSync(join(t.box, 'a.txt'), 'agent\n')
    expect(await t.sync()).toBe(false)
    expect(t.logs.join('\n')).toContain('incomplete')
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\n')
  })

  test('an altered piece is refused and nothing is applied', async () => {
    const t = setup({
      tamper: (b) => {
        const c = Buffer.from(b)
        c[c.length - 2] = c[c.length - 2] === 0x41 ? 0x42 : 0x41
        return c
      },
    })
    writeFileSync(join(t.box, 'a.txt'), 'agent\n')
    expect(await t.sync()).toBe(false)
    expect(t.logs.join('\n')).toContain('checksum')
    expect(readFileSync(join(t.root, 'a.txt'), 'utf8')).toBe('one\n')
  })
})
