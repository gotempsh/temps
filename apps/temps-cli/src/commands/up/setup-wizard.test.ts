// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { execFileSync } from 'node:child_process'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setupClient } from '../../lib/api-client.js'
import { runWithApi, type MockRoute } from '../../lib/mock-api.js'
import { detectPackageManager, matchesConnectionHost, runSetupWizard } from './setup-wizard.js'

describe('matchesConnectionHost', () => {
  test('matches a github connection to a github.com remote', () => {
    expect(matchesConnectionHost('github_app', 'github.com')).toBe(true)
  })

  test('matches a self-hosted gitlab host', () => {
    expect(matchesConnectionHost('gitlab', 'gitlab.mycompany.com')).toBe(true)
  })

  test('does not cross-match different providers', () => {
    expect(matchesConnectionHost('github_app', 'gitlab.com')).toBe(false)
  })

  test('treats a missing account type as no match rather than throwing', () => {
    expect(matchesConnectionHost(null, 'github.com')).toBe(false)
    expect(matchesConnectionHost(undefined, 'github.com')).toBe(false)
  })

  test('is case-insensitive on both sides', () => {
    expect(matchesConnectionHost('GitHub_App', 'GITHUB.COM')).toBe(true)
  })
})

describe('detectPackageManager', () => {
  const temporaryDirectories: string[] = []

  afterEach(async () => {
    await Promise.all(
      temporaryDirectories.splice(0).map((path) => rm(path, { recursive: true, force: true }))
    )
  })

  async function fixtureDirectory(): Promise<string> {
    const directory = await mkdtemp(join(tmpdir(), 'temps-setup-wizard-test-'))
    temporaryDirectories.push(directory)
    return directory
  }

  test('detects pnpm from its lockfile', async () => {
    const dir = await fixtureDirectory()
    await writeFile(join(dir, 'pnpm-lock.yaml'), '')
    expect(detectPackageManager(dir)).toBe('pnpm')
  })

  test('detects yarn from its lockfile', async () => {
    const dir = await fixtureDirectory()
    await writeFile(join(dir, 'yarn.lock'), '')
    expect(detectPackageManager(dir)).toBe('yarn')
  })

  test('detects bun from bun.lock or bun.lockb', async () => {
    const dir = await fixtureDirectory()
    await writeFile(join(dir, 'bun.lock'), '')
    expect(detectPackageManager(dir)).toBe('bun')
  })

  test('detects npm from package-lock.json', async () => {
    const dir = await fixtureDirectory()
    await writeFile(join(dir, 'package-lock.json'), '')
    expect(detectPackageManager(dir)).toBe('npm')
  })

  test('falls back to npm when no lockfile is present', async () => {
    const dir = await fixtureDirectory()
    expect(detectPackageManager(dir)).toBe('npm')
  })

  test('prefers pnpm over other lockfiles when multiple are present', async () => {
    const dir = await fixtureDirectory()
    await writeFile(join(dir, 'pnpm-lock.yaml'), '')
    await writeFile(join(dir, 'package-lock.json'), '')
    expect(detectPackageManager(dir)).toBe('pnpm')
  })
})

describe('the first deployment of a project the wizard creates', () => {
  /** Set up a project from a Git checkout; `status` answers for its deployment. */
  async function setUp(status: MockRoute) {
    const checkout = await mkdtemp(join(tmpdir(), 'temps-wizard-'))
    const before = process.cwd()
    try {
      execFileSync('git', ['init', '-q'], { cwd: checkout })
      execFileSync('git', ['remote', 'add', 'origin', 'https://github.com/acme/shop.git'], { cwd: checkout })
      // The wizard reads and links the directory it runs in.
      process.chdir(checkout)
      return await runWithApi(
        (program) => {
          program.command('wizard').action(async () => {
            await setupClient()
            await runSetupWizard({ name: 'shop', preset: 'nextjs', branch: 'main', noServices: true, yes: true })
          })
        },
        ['wizard'],
        {
          'GET /git-connections': { connections: [{ id: 3, account_type: 'github', account_name: 'acme' }], total_count: 1 },
          'GET /git-connections/3/repositories': {
            repositories: [{ id: 4, owner: 'acme', name: 'shop', clone_url: 'https://github.com/acme/shop.git' }],
            total_count: 1,
          },
          'POST /projects': { id: 7, slug: 'shop', name: 'shop' },
          'POST /projects/7/trigger-pipeline': { message: 'Pipeline triggered' },
          'GET /projects/7/last-deployment': { deployment: { id: 42 } },
          'GET /projects/7/deployments/42': status,
          'GET /projects/7/deployments/42/jobs': { jobs: [] },
        }
      )
    } finally {
      process.chdir(before)
      await rm(checkout, { recursive: true, force: true })
    }
  }

  test('exits 3 when its outcome is unknown, 1 when it failed and 0 when it completed', async () => {
    const refused = await setUp(() =>
      Response.json({ title: 'Forbidden', detail: 'not allowed' }, { status: 403, headers: { 'content-type': 'application/problem+json' } })
    )
    expect(refused.error).toBeUndefined()
    expect(refused.requests).toContain('GET /projects/7/deployments/42')
    expect(refused.exitCode).toBe(3)
    expect((await setUp({ id: 42, status: 'failed' })).exitCode).toBe(1)
    expect((await setUp({ id: 42, status: 'completed' })).exitCode).toBe(0)
  })
})
