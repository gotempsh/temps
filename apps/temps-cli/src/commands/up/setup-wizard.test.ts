// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, spyOn, test } from 'bun:test'
import { execFileSync } from 'node:child_process'
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setupClient } from '../../lib/api-client.js'
import { runWithApi, type MockRoute } from '../../lib/mock-api.js'
import * as prompts from '../../ui/prompts.js'
import * as localImage from '../deploy/deploy-local-image.js'
import * as staticSite from '../deploy/deploy-static.js'
import { registerUpCommand } from './index.js'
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

describe('a setup that deploys nothing', () => {
  const wizard = async (options: Parameters<typeof runSetupWizard>[0], routes: Record<string, MockRoute>) => {
    const directory = await mkdtemp(join(tmpdir(), 'temps-wizard-'))
    await writeFile(join(directory, 'index.html'), '<h1>hi</h1>')
    const before = process.cwd()
    process.chdir(directory)
    try {
      return await runWithApi(
        (program) => {
          program.command('wizard').action(async () => {
            await setupClient()
            await runSetupWizard({ name: 'shop', noServices: true, yes: true, ...options })
          })
        },
        ['wizard'],
        { 'POST /projects': { id: 7, slug: 'shop', name: 'shop' }, ...routes }
      )
    } finally {
      process.chdir(before)
      await rm(directory, { recursive: true, force: true })
    }
  }

  test('exits 1 when the manual fallback is declined', async () => {
    const confirm = spyOn(prompts, 'promptConfirm').mockResolvedValue(false)
    try {
      const run = await wizard({ preset: 'nextjs', branch: 'main' }, { 'GET /git-connections': { connections: [], total_count: 0 } })
      expect(confirm).toHaveBeenCalledTimes(1)
      expect(run.stdout).toContain('Setup cancelled')
      expect(run.requests).not.toContain('POST /projects')
      expect(run.exitCode).toBe(1)
    } finally {
      confirm.mockRestore()
    }
  })

  test('exits 1 when the first deployment cannot be prepared', async () => {
    const dockerfile = await wizard({ preset: 'nextjs', manual: true }, {})
    expect(dockerfile.requests).toContain('POST /projects')
    expect(dockerfile.stdout + dockerfile.stderr).toContain('Could not generate Dockerfile from preset')
    expect(dockerfile.exitCode).toBe(1)

    const lost = () => {
      throw new Error('connection lost')
    }
    const site = await wizard(
      { static: true, staticDir: '.' },
      {
        'GET /projects/by-slug/shop': { id: 7, slug: 'shop', name: 'shop' },
        'GET /projects/7/environments': [{ id: 9, name: 'production' }],
        'POST /projects/7/upload/static': lost,
      }
    )
    expect(site.stdout + site.stderr).toContain('Static deploy failed')
    expect(site.exitCode).toBe(1)
    // The build itself needs Docker; only how the wizard ends is tested here.
    const deploy = spyOn(localImage, 'deployLocalImage').mockRejectedValue(new Error('no Docker'))
    try {
      const build = await wizard({ preset: 'dockerfile', manual: true }, {})
      expect(deploy).toHaveBeenCalledTimes(1)
      expect(build.stdout + build.stderr).toContain('Automatic build failed')
      expect(build.exitCode).toBe(1)
    } finally {
      deploy.mockRestore()
    }
  })
})

describe('the first deployment of a project the wizard creates', () => {
  /** Set up a project from a Git checkout; `status` answers for its deployment. */
  async function setUp(status: MockRoute, extra: Record<string, MockRoute> = {}, staleProject?: string, args?: string[]) {
    const checkout = await mkdtemp(join(tmpdir(), 'temps-wizard-'))
    const before = process.cwd()
    try {
      execFileSync('git', ['init', '-q'], { cwd: checkout })
      execFileSync('git', ['remote', 'add', 'origin', 'https://github.com/acme/shop.git'], { cwd: checkout })
      // The wizard reads and links the directory it runs in.
      process.chdir(checkout)
      if (staleProject) {
        await mkdir('.temps')
        await writeFile('.temps/config.json', JSON.stringify({ projectSlug: staleProject }))
      }
      return await runWithApi(
        (program) => {
          registerUpCommand(program)
          program.command('wizard').action(async () => {
            await setupClient()
            await runSetupWizard({ name: 'shop', preset: 'nextjs', branch: 'main', noServices: true, yes: true })
          })
        },
        staleProject || args
          ? ['up', '--yes', '--name', 'shop', '--preset', 'nextjs', '--branch', 'main', '--no-services', ...(args ?? [])]
          : ['wizard'],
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
          ...extra,
        }
      )
    } finally {
      process.chdir(before)
      await rm(checkout, { recursive: true, force: true })
    }
  }

  const forbidden = () =>
    Response.json({ title: 'Forbidden', detail: 'not allowed' }, { status: 403, headers: { 'content-type': 'application/problem+json' } })

  test('exits 3 when nobody may look the deployment up', async () => {
    const run = await setUp({ id: 42, status: 'completed' }, { 'GET /projects/7/last-deployment': forbidden })
    expect(run.requests).toContain('POST /projects/7/trigger-pipeline')
    expect(run.requests).not.toContain('GET /projects/7/deployments/42')
    expect(run.stdout + run.stderr).toContain('its status could not be read')
    expect(run.stdout + run.stderr).toContain('not allowed')
    expect(run.exitCode).toBe(3)
  })

  test('looks again after a temporary error', async () => {
    let asked = 0
    const run = await setUp(
      { id: 42, status: 'completed' },
      {
        'GET /projects/7/last-deployment': () =>
          ++asked === 1 ? new Response('restarting', { status: 503 }) : { deployment: { id: 42 } },
      }
    )
    expect(asked).toBe(2)
    expect(run.exitCode).toBe(0)
  })

  test('counts, not the saved project that no longer exists', async () => {
    const gone = () =>
      Response.json({ title: 'Not Found', detail: 'no such project' }, { status: 404, headers: { 'content-type': 'application/problem+json' } })
    const missing = { 'GET /projects/by-slug/old-shop': gone }
    const completed = await setUp({ id: 42, status: 'completed' }, missing, 'old-shop')
    expect(completed.stdout + completed.stderr).toContain('Setting up a new project instead')
    expect(completed.requests).toContain('GET /projects/7/deployments/42')
    expect(completed.exitCode).toBe(0)
    expect((await setUp({ id: 42, status: 'failed' }, missing, 'old-shop')).exitCode).toBe(1)
    const unread = await setUp({ id: 42 }, { ...missing, 'GET /projects/7/last-deployment': forbidden }, 'old-shop')
    expect(unread.exitCode).toBe(3)
  })

  test('is only started with --no-wait, for a new and for a stale saved project', async () => {
    const routes = {
      'GET /projects/7/last-deployment': forbidden,
      'GET /projects/by-slug/old-shop': () => Response.json({ title: 'Not Found' }, { status: 404 }),
    }
    for (const saved of [undefined, 'old-shop']) {
      const run = await setUp(forbidden, routes, saved, ['--no-wait'])
      expect(run.requests).toContain('POST /projects/7/trigger-pipeline')
      expect(run.requests).not.toContain('GET /projects/7/last-deployment')
      expect(run.stdout).toContain('Deployment running in background')
      expect(run.exitCode).toBe(0)
    }
  })

  test('hands --no-wait to the static and the local image deploy', async () => {
    const site = spyOn(staticSite, 'deployStatic').mockResolvedValue(undefined)
    const image = spyOn(localImage, 'deployLocalImage').mockResolvedValue(undefined)
    const stale = { 'GET /projects/by-slug/old-shop': () => Response.json({ title: 'Not Found' }, { status: 404 }) }
    try {
      for (const saved of [undefined, 'old-shop']) {
        await setUp(forbidden, stale, saved, ['--static', '--static-dir', '.', '--no-wait'])
        expect(site.mock.lastCall?.[0]).toMatchObject({ project: 'shop', wait: false })
        await setUp(forbidden, stale, saved, ['--manual', '--preset', 'dockerfile', '--no-wait'])
        expect(image.mock.lastCall?.[0]).toMatchObject({ project: 'shop', wait: false })
      }
      expect(site).toHaveBeenCalledTimes(2)
      expect(image).toHaveBeenCalledTimes(2)
    } finally {
      site.mockRestore()
      image.mockRestore()
    }
  })

  test('exits 1 when it never appears', async () => {
    const realSetTimeout = globalThis.setTimeout
    // Do not wait out the two seconds between the lookups.
    const timers = spyOn(globalThis, 'setTimeout').mockImplementation(((run: () => void, ms?: number) =>
      realSetTimeout(run, ms === 2000 ? 0 : ms)) as typeof setTimeout)
    try {
      const run = await setUp({ id: 42, status: 'completed' }, { 'GET /projects/7/last-deployment': { deployment: null } })
      expect(run.stdout + run.stderr).toContain('Could not locate the deployment to track')
      expect(run.exitCode).toBe(1)
    } finally {
      timers.mockRestore()
    }
  })

  test('exits 3 when its outcome is unknown, 1 when it failed and 0 when it completed', async () => {
    const refused = await setUp(forbidden)
    expect(refused.error).toBeUndefined()
    expect(refused.requests).toContain('GET /projects/7/deployments/42')
    expect(refused.exitCode).toBe(3)
    expect((await setUp({ id: 42, status: 'failed' })).exitCode).toBe(1)
    expect((await setUp({ id: 42, status: 'completed' })).exitCode).toBe(0)
  })
})
