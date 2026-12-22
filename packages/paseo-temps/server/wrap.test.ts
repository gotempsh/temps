// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { chmodSync, mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import { findTemps, launchWrap, wantsSandbox } from './wrap'

const dirs: string[] = []
afterEach(() => {
  for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
})

describe('wantsSandbox', () => {
  test('a provider id ending in -temps opts in', () => {
    expect(wantsSandbox('codex-temps', {})).toBe(true)
    expect(wantsSandbox('claude-temps', {})).toBe(true)
  })

  test('the temps=sandbox label opts in any provider', () => {
    expect(wantsSandbox('claude', { temps: 'sandbox' })).toBe(true)
  })

  test('everything else stays local', () => {
    expect(wantsSandbox('codex', {})).toBe(false)
    expect(wantsSandbox('temps-codex', { temps: 'local' })).toBe(false)
  })
})

test('launchWrap names the workspace, syncs a git checkout and ends with --', () => {
  const repo = mkdtempSync(join(tmpdir(), 'paseo-temps-'))
  dirs.push(repo)
  // A worktree has a `.git` file; an agent may work in a subdirectory.
  writeFileSync(join(repo, '.git'), 'gitdir: /elsewhere\n')
  mkdirSync(join(repo, 'packages', 'app'), { recursive: true })
  for (const cwd of [repo, join(repo, 'packages', 'app')]) {
    expect(launchWrap('/usr/local/bin/temps', cwd)).toEqual([
      '/usr/local/bin/temps',
      'run',
      '--workspace',
      cwd,
      '--sync-every',
      '5',
      '--',
    ])
  }
})

test('launchWrap does not ask for syncing outside git, which the CLI would refuse', () => {
  const dir = mkdtempSync(join(tmpdir(), 'paseo-temps-'))
  dirs.push(dir)
  expect(launchWrap('/usr/local/bin/temps', dir)).toEqual(['/usr/local/bin/temps', 'run', '--workspace', dir, '--'])
})

test('launchWrap goes by where a symlinked directory really is', () => {
  const repo = mkdtempSync(join(tmpdir(), 'paseo-temps-'))
  const plain = mkdtempSync(join(tmpdir(), 'paseo-temps-'))
  dirs.push(repo, plain)
  writeFileSync(join(repo, '.git'), 'gitdir: /elsewhere\n')
  mkdirSync(join(repo, 'packages', 'app'), { recursive: true })
  // Outside any checkout by name, in one in fact: git and the CLI sync it.
  const into = join(plain, 'app')
  symlinkSync(join(repo, 'packages', 'app'), into)
  expect(launchWrap('/usr/local/bin/temps', into)).toEqual([
    '/usr/local/bin/temps',
    'run',
    '--workspace',
    into,
    '--sync-every',
    '5',
    '--',
  ])
  // In a checkout by name, outside one in fact: the CLI would refuse to sync it.
  const out = join(repo, 'scratch')
  symlinkSync(plain, out)
  expect(launchWrap('/usr/local/bin/temps', out)).toEqual(['/usr/local/bin/temps', 'run', '--workspace', out, '--'])
})

describe('findTemps', () => {
  test('returns the first executable temps on PATH', () => {
    const a = mkdtempSync(join(tmpdir(), 'paseo-temps-'))
    const b = mkdtempSync(join(tmpdir(), 'paseo-temps-'))
    dirs.push(a, b)
    writeFileSync(join(a, 'temps'), 'not executable')
    writeFileSync(join(b, 'temps'), '#!/bin/sh\n')
    chmodSync(join(b, 'temps'), 0o755)
    expect(findTemps(['relative/dir', a, b].join(':'))).toBe(join(b, 'temps'))
  })

  test('skips a directory named temps', () => {
    const a = mkdtempSync(join(tmpdir(), 'paseo-temps-'))
    const b = mkdtempSync(join(tmpdir(), 'paseo-temps-'))
    dirs.push(a, b)
    mkdirSync(join(a, 'temps'))
    writeFileSync(join(b, 'temps'), '#!/bin/sh\n')
    chmodSync(join(b, 'temps'), 0o755)
    expect(findTemps([a, b].join(':'))).toBe(join(b, 'temps'))
  })

  test('returns null when there is none', () => {
    expect(findTemps('/nonexistent-dir')).toBeNull()
    expect(findTemps(undefined)).toBeNull()
  })
})
