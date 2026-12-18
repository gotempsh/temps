// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { execFileSync, spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import {
  advanceScript,
  applyPatch,
  baselineScript,
  buildRemoteCommand,
  buildUploadBundle,
  chunk,
  identifyWorkspace,
  parsePullOutput,
  pullScript,
  READY_MARKER,
  readState,
  remoteDir,
  shq,
  workspaceKey,
  writeState,
} from './workspace'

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

/** Unpack an upload bundle the way the sandbox does. */
function unpack(bundle: { tree: Buffer; gitDir: Buffer | null }, into: string): void {
  writeFileSync(join(into, '..', 'tree.tgz'), bundle.tree)
  execFileSync('tar', ['-xzf', join(into, '..', 'tree.tgz'), '-C', into])
  if (bundle.gitDir) {
    writeFileSync(join(into, '..', 'git.tgz'), bundle.gitDir)
    execFileSync('tar', ['-xzf', join(into, '..', 'git.tgz'), '-C', into])
    execFileSync('git', ['-C', into, 'reset', '-q'])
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
  })

  test('state round-trips and a corrupt file reads as empty', () => {
    const file = join(scratch(), 'state.json')
    expect(readState(file)).toEqual({})
    writeState(
      { k: { sandboxId: 'sbx_1', root: '/r', branch: null, apiUrl: 'u', createdAt: 't' } },
      file,
    )
    expect(readState(file).k?.sandboxId).toBe('sbx_1')
    writeFileSync(file, '{not json')
    expect(readState(file)).toEqual({})
  })
})

describe('remote command', () => {
  test('quotes every argument so the shell passes it through verbatim', () => {
    const d = scratch()
    const cmd = buildRemoteCommand({
      dir: d,
      binary: 'printf',
      args: ['%s|', "it's", '$HOME', 'a b', '"q"'],
      tty: true,
      tab: `t${Date.now()}`,
    })
    const r = sh('/', cmd)
    expect(r.code).toBe(0)
    expect(r.stdout).toBe(`it's|$HOME|a b|"q"|`)
  })

  test('runs in the mapped directory and records its pid', () => {
    const d = scratch()
    const tab = `t${Date.now()}`
    const r = sh('/', buildRemoteCommand({ dir: d, binary: 'pwd', args: [], tty: true, tab }))
    expect(r.stdout.trim()).toBe(d)
    expect(existsSync(`/tmp/temps-run/${tab}.pid`)).toBe(true)
    rmSync(`/tmp/temps-run/${tab}.pid`, { force: true })
  })

  test('only piped mode switches the PTY to raw', () => {
    const base = { dir: '/w', binary: 'claude', args: [], tab: 't' }
    expect(buildRemoteCommand({ ...base, tty: false })).toStartWith('stty raw -echo')
    expect(buildRemoteCommand({ ...base, tty: true })).not.toContain('stty')
  })

  test('piped mode prints exactly the marker the client waits for, before the program', () => {
    const d = scratch()
    const r = sh('/', buildRemoteCommand({ dir: d, binary: 'echo', args: ['hi'], tty: false, tab: `t${Date.now()}` }))
    expect(r.stdout).toBe(`${READY_MARKER}hi\n`)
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

  test("brings the agent's edits, new files and deletions back, once", () => {
    const root = gitRepo()
    writeFileSync(join(root, 'a.txt'), 'local edit before upload\n')
    const bundle = buildUploadBundle(identifyWorkspace(root, 'u'))
    const box = join(scratch(), 'workspace')
    mkdirSync(box)
    unpack(bundle, box)
    expect(sh(box, baselineScript(box)).code).toBe(0)

    // Nothing changed yet: an empty pull.
    let out = sh(box, pullScript(box))
    expect(out.code).toBe(0)
    expect(parsePullOutput(out.stdout).patch).toBe('')

    // The agent edits, adds a binary file, deletes one, and even commits.
    writeFileSync(join(box, 'a.txt'), 'local edit before upload\nagent line\n')
    writeFileSync(join(box, 'logo.bin'), Buffer.from([0, 1, 2, 255, 0, 7]))
    rmSync(join(box, 'src', 'b.txt'))
    execFileSync('git', ['-C', box, '-c', 'user.email=a@example.test', '-c', 'user.name=A', 'commit', '-qam', 'agent'])

    out = sh(box, pullScript(box))
    expect(out.code).toBe(0)
    const { tree, patch } = parsePullOutput(out.stdout)
    const applied = applyPatch(root, patch)
    expect(applied.ok).toBe(true)
    expect(readFileSync(join(root, 'a.txt'), 'utf8')).toBe('local edit before upload\nagent line\n')
    expect(readFileSync(join(root, 'logo.bin'))).toEqual(Buffer.from([0, 1, 2, 255, 0, 7]))
    expect(existsSync(join(root, 'src', 'b.txt'))).toBe(false)

    // After advancing, the same changes are not sent again.
    expect(sh(box, advanceScript(box, tree)).code).toBe(0)
    expect(parsePullOutput(sh(box, pullScript(box)).stdout).patch).toBe('')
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

    const { patch } = parsePullOutput(sh(box, pullScript(box)).stdout)
    const applied = applyPatch(root, patch)
    expect(applied.ok).toBe(false)
    const saved = applied.message.match(/saved at (\S+);/)?.[1]
    expect(saved && readFileSync(saved, 'utf8')).toBe(patch)
    expect(readFileSync(join(root, 'a.txt'), 'utf8')).toBe('someone edited this locally meanwhile\n')
    if (saved) rmSync(saved)
  })

  test('pull refuses a sandbox that has no baseline', () => {
    const box = scratch()
    execFileSync('git', ['init', '-q'], { cwd: box })
    const r = sh(box, pullScript(box))
    expect(r.code).toBe(3)
    expect(r.stderr).toContain('no baseline')
  })

  test('parsePullOutput rejects output that does not start with a tree id', () => {
    expect(() => parsePullOutput('motd banner\ndiff --git')).toThrow(/unexpected output/)
  })
})

test('chunk splits at the size and never returns nothing', () => {
  expect(chunk(Buffer.alloc(10), 4).map((b) => b.length)).toEqual([4, 4, 2])
  expect(chunk(Buffer.alloc(0), 4).map((b) => b.length)).toEqual([0])
})
