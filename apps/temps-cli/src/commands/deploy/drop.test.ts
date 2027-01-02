// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { mkdtemp, mkdir, rm, symlink, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  assertUploadable,
  buildConfigChanges,
  normalizeDirectory,
  selectCandidate,
  selectEnvironment,
  slugName,
  zipDirectory,
  collectDropFiles,
  describeSkipped,
  deployUploadedSource,
  deploymentEndedUnsuccessfully,
  removeIncompleteProject,
  UploadOutcomeUnknownError,
} from './drop'
import { spawnSync } from 'node:child_process'

const temporaryDirectories: string[] = []

afterEach(async () => {
  await Promise.all(
    temporaryDirectories.splice(0).map((path) =>
      rm(path, { recursive: true, force: true })
    )
  )
})

async function fixtureDirectory(): Promise<string> {
  const directory = await mkdtemp(join(tmpdir(), 'temps-drop-test-'))
  temporaryDirectories.push(directory)
  return directory
}

async function archiveEntries(archive: Blob): Promise<string[]> {
  const directory = await fixtureDirectory()
  const path = join(directory, 'archive.zip')
  await writeFile(path, new Uint8Array(await archive.arrayBuffer()))
  const listing = spawnSync('unzip', ['-Z1', path], { encoding: 'utf8' })
  return listing.stdout.split('\n').filter(Boolean).sort()
}

describe('drop archive preparation', () => {
  test('slugifies names and falls back when no usable name exists', () => {
    expect(slugName('  My Project!  ')).toBe('my-project')
    expect(slugName('🔥')).toMatch(/^drop-[a-z0-9]{8}$/)
  })

  test('rejects symbolic links instead of following them', async () => {
    const directory = await fixtureDirectory()
    await writeFile(join(directory, 'index.html'), 'ok')
    await symlink('/etc/passwd', join(directory, 'passwd'))

    await expect(zipDirectory(directory)).rejects.toThrow(
      'does not follow symbolic links'
    )
  })

  test('does not package common secrets or dependency trees', async () => {
    const directory = await fixtureDirectory()
    await mkdir(join(directory, 'node_modules/pkg'), { recursive: true })
    await mkdir(join(directory, '.git'), { recursive: true })
    await writeFile(join(directory, 'index.html'), 'ok')
    await writeFile(join(directory, '.env'), 'TOKEN=secret')
    await writeFile(join(directory, 'server.key'), 'secret')
    await writeFile(join(directory, '.git/config'), 'secret')
    await writeFile(join(directory, 'node_modules/pkg/index.js'), 'secret')

    const archive = await zipDirectory(directory)
    try {
      const archiveText = Buffer.from(await archive.archive.arrayBuffer()).toString('latin1')
      expect(archiveText).toContain('index.html')
      expect(archiveText).not.toContain('.env')
      expect(archiveText).not.toContain('server.key')
      expect(archiveText).not.toContain('.git/config')
      expect(archiveText).not.toContain('node_modules')
    } finally {
      archive.cleanup()
    }
  })

  test('leaves out what .gitignore and .tempsignore ignore, and reports it', async () => {
    const directory = await fixtureDirectory()
    await mkdir(join(directory, 'local-data/db'), { recursive: true })
    await mkdir(join(directory, 'web/tmp'), { recursive: true })
    await mkdir(join(directory, 'src'), { recursive: true })
    await writeFile(join(directory, '.gitignore'), 'local-data/\n*.log\n!keep.log\n')
    await writeFile(join(directory, '.tempsignore'), 'evidence.txt\n')
    await writeFile(join(directory, 'web/.gitignore'), 'tmp/\n')
    await writeFile(join(directory, 'index.html'), 'ok')
    await writeFile(join(directory, 'src/app.js'), 'ok')
    await writeFile(join(directory, 'local-data/db/rows.bin'), 'private')
    await writeFile(join(directory, 'debug.log'), 'private')
    await writeFile(join(directory, 'keep.log'), 'kept')
    await writeFile(join(directory, 'evidence.txt'), 'private')
    await writeFile(join(directory, 'web/tmp/cache.bin'), 'private')
    await writeFile(join(directory, 'web/page.html'), 'ok')
    // An ignored symbolic link is left out instead of failing the upload.
    await symlink('/etc/passwd', join(directory, 'local-data/link'))

    const archive = await zipDirectory(directory)
    try {
      expect(await archiveEntries(archive.archive)).toEqual([
        '.gitignore', '.tempsignore', 'index.html', 'keep.log', 'src/app.js',
        'web/.gitignore', 'web/page.html',
      ])
      expect(archive.skipped).toEqual(['debug.log', 'evidence.txt', 'local-data/', 'web/tmp/'])
      expect(describeSkipped(archive.skipped)).toContain('local-data/')
    } finally {
      archive.cleanup()
    }
  })

  test('an ignore file cannot re-include a secret', async () => {
    const directory = await fixtureDirectory()
    await writeFile(join(directory, '.gitignore'), '!.env\n!server.key\n')
    await writeFile(join(directory, 'index.html'), 'ok')
    await writeFile(join(directory, '.env'), 'TOKEN=secret')
    await writeFile(join(directory, 'server.key'), 'secret')

    const { files, skipped } = await collectDropFiles(directory)
    expect(files).toEqual(['.gitignore', 'index.html'])
    expect(skipped).toEqual(['.env', 'server.key'])
  })

  test('refuses a name with a carriage return instead of letting zip split it', async () => {
    const directory = await fixtureDirectory()
    await writeFile(join(directory, 'index.html'), 'ok')
    await writeFile(join(directory, '.env'), 'TOKEN=secret')
    await writeFile(join(directory, 'index.html\r.env'), 'decoy')

    await expect(zipDirectory(directory)).rejects.toThrow('line break')
  })

  test('leaves out a named pipe instead of blocking on it', async () => {
    const directory = await fixtureDirectory()
    await writeFile(join(directory, 'index.html'), 'ok')
    if (spawnSync('mkfifo', [join(directory, 'pipe')]).status !== 0) return
    const { files, skipped } = await collectDropFiles(directory)
    expect(files).toEqual(['index.html'])
    expect(skipped).toEqual(['pipe'])
  })

  test('refuses a folder where everything is ignored', async () => {
    const directory = await fixtureDirectory()
    await writeFile(join(directory, '.gitignore'), '*\n')
    await writeFile(join(directory, 'index.html'), 'ok')

    await expect(zipDirectory(directory)).rejects.toThrow('Nothing to upload')
  })

  test('caps the left-out listing', () => {
    const listing = describeSkipped(Array.from({ length: 25 }, (_, i) => `f${i}`), 20)
    expect(listing).toContain('f19')
    expect(listing).not.toContain('f20')
    expect(listing).toContain('and 5 more')
  })
})

function candidate(directory: string, preset: string) {
  return {
    directory,
    preset,
    label: preset,
    confidence: 'high',
    reason: 'detected',
    isStatic: false,
  }
}

const environments = [
  { id: 1, name: 'staging' },
  { id: 2, name: 'production' },
] as unknown as Parameters<typeof selectEnvironment>[0]

describe('drop target selection', () => {
  test('normalizes build directories to a bare relative path', () => {
    expect(normalizeDirectory(undefined)).toBe('.')
    expect(normalizeDirectory('')).toBe('.')
    expect(normalizeDirectory('./api')).toBe('api')
    expect(normalizeDirectory('.')).toBe('.')
    // Spellings older projects still have stored.
    for (const root of ['/', './', ' ', './/']) expect(normalizeDirectory(root)).toBe('.')
    for (const web of ['apps/web/', '/apps/web', './apps/web', 'apps\\web']) {
      expect(normalizeDirectory(web)).toBe('apps/web')
    }
    // A different directory stays different.
    expect(normalizeDirectory('.config/web')).toBe('.config/web')
    expect(normalizeDirectory('../web')).toBe('../web')
  })

  test('picks the first candidate when creating a project', () => {
    const candidates = [candidate('web', 'nextjs'), candidate('api', 'docker-compose')]
    expect(selectCandidate(candidates, {})?.directory).toBe('web')
  })

  test('prefers the existing project build directory over detection order', () => {
    const candidates = [candidate('web', 'nextjs'), candidate('api', 'docker-compose')]
    expect(selectCandidate(candidates, {}, { directory: './api', preset: null })?.directory).toBe('api')
    // No candidate matches the stored directory — fall back rather than fail.
    expect(selectCandidate(candidates, {}, { directory: 'gone', preset: 'docker-compose' })?.directory).toBe('web')
  })

  test('explicit --preset/--directory still win over the existing directory', () => {
    const candidates = [candidate('web', 'nextjs'), candidate('api', 'docker-compose')]
    const current = { directory: 'api', preset: 'docker-compose' }
    expect(selectCandidate(candidates, { preset: 'nextjs' }, current)?.directory).toBe('web')
    expect(selectCandidate(candidates, { directory: 'web' }, current)?.directory).toBe('web')
    expect(selectCandidate(candidates, { preset: 'astro' }, current)).toBeUndefined()
  })

  test('keeps the configured preset when its directory offers several', () => {
    const candidates = [candidate('.', 'nixpacks-php'), candidate('.', 'vite'), candidate('api', 'vite')]
    const current = { directory: '/', preset: 'vite' }
    expect(selectCandidate(candidates, {}, current)).toBe(candidates[1])
    // An option decides only what it names; the project decides the rest.
    expect(selectCandidate(candidates, { directory: '.' }, current)).toBe(candidates[1])
    expect(selectCandidate([...candidates].reverse(), { preset: 'vite' }, current)).toBe(candidates[1])
    expect(selectCandidate(candidates, { preset: 'nixpacks-php' }, current)).toBe(candidates[0])
    // The preset is not detected there any more: the directory still decides.
    expect(selectCandidate(candidates, {}, { directory: '.', preset: 'astro' })).toBe(candidates[0])
  })

  test('accepts upload-backed projects and redirects the others', () => {
    expect(() => assertUploadable({ slug: 'a', source_type: 'uploaded_source' })).not.toThrow()
    expect(() => assertUploadable({ slug: 'a', source_type: 'static_files' })).not.toThrow()
    expect(() => assertUploadable({ slug: 'paseo-hub', source_type: 'git' })).toThrow(
      /deploy --project paseo-hub/
    )
    expect(() => assertUploadable({ slug: 'paseo-hub', source_type: 'docker_image' })).toThrow(
      /deploy:image --project paseo-hub/
    )
  })

  test('a rejected project is told how to allow the drop, not just that it cannot', () => {
    expect(() => assertUploadable({ slug: 'paseo-hub', source_type: 'git' })).toThrow(
      /projects source --project paseo-hub --allow-alternate/
    )
  })

  test('opting into alternate sources makes any project droppable', () => {
    // The whole point of the opt-in: a Git project keeps its repository and
    // still accepts an archive.
    expect(() =>
      assertUploadable({
        slug: 'paseo-hub',
        source_type: 'git',
        allow_alternate_sources: true,
      })
    ).not.toThrow()
    expect(() =>
      assertUploadable({
        slug: 'paseo-hub',
        source_type: 'docker_image',
        allow_alternate_sources: true,
      })
    ).not.toThrow()
    // Explicitly off, and absent, both still reject.
    expect(() =>
      assertUploadable({
        slug: 'paseo-hub',
        source_type: 'git',
        allow_alternate_sources: false,
      })
    ).toThrow()
    expect(() =>
      assertUploadable({
        slug: 'paseo-hub',
        source_type: 'git',
        allow_alternate_sources: null,
      })
    ).toThrow()
  })

  test('reports only the build settings that actually changed', () => {
    const project = { directory: './web', preset: 'nextjs' }
    expect(buildConfigChanges(project, candidate('web', 'nextjs'))).toEqual([])
    expect(buildConfigChanges(project, candidate('api', 'nextjs'))).toEqual([
      'directory web → api',
    ])
    expect(buildConfigChanges(project, candidate('web', 'astro'))).toEqual([
      'preset nextjs → astro',
    ])
    for (const [stored, detected] of [['/', '.'], ['./', '.'], ['apps/web/', 'apps/web']] as const) {
      expect(buildConfigChanges({ directory: stored, preset: 'nextjs' }, candidate(detected, 'nextjs'))).toEqual([])
    }
    expect(buildConfigChanges({ directory: '.', preset: null }, candidate('.', 'astro'))).toEqual([
      'preset none → astro',
    ])
  })

  test('defaults to production and reports unknown environment names', () => {
    expect(selectEnvironment(environments, undefined, 'app').name).toBe('production')
    expect(selectEnvironment(environments, 'staging', 'app').id).toBe(1)
    expect(() => selectEnvironment(environments, 'preview', 'app')).toThrow(
      /no environment named "preview" \(available: staging, production\)/
    )
    expect(() => selectEnvironment([], undefined, 'app')).toThrow('has no environments')
  })
})

// #2412: the server commits a source deployment before it answers, so a lost
// answer must be resolved by the upload's ID, never by guessing or by
// reporting a failure for a deployment that is running.
describe('source upload request id', () => {
  const archive = new Blob([new Uint8Array([80, 75, 5, 6])], { type: 'application/zip' })
  const base = { projectId: 4, environmentId: 7, archive, uploadRequestId: 'attempt-1', delayMs: 0 }

  test('the upload carries the request id and a successful answer is used as is', async () => {
    const sent: string[] = []
    const deployment = await deployUploadedSource({
      ...base,
      upload: async ({ uploadRequestId }) => {
        sent.push(uploadRequestId)
        return { data: { id: 31, slug: 'app-31' } }
      },
      lookup: async () => {
        throw new Error('no lookup after a successful answer')
      },
    })
    expect(deployment).toEqual({ id: 31, slug: 'app-31' })
    expect(sent).toEqual(['attempt-1'])
  })

  test('a lost answer is resolved by looking the deployment up by its id', async () => {
    const looked: unknown[] = []
    const deployment = await deployUploadedSource({
      ...base,
      upload: async () => {
        throw new TypeError('fetch failed: socket hang up')
      },
      lookup: async (path) => {
        looked.push(path)
        return looked.length < 2 ? {} : { data: { id: 32, slug: 'app-32' } }
      },
    })
    expect(deployment).toEqual({ id: 32, slug: 'app-32' })
    expect(looked[0]).toEqual({ project_id: 4, environment_id: 7, upload_request_id: 'attempt-1' })
  })

  test('a proxy error is checked against the server before it is reported', async () => {
    const deployment = await deployUploadedSource({
      ...base,
      upload: async () => ({ error: { title: 'Bad Gateway' }, response: { status: 524 } }),
      lookup: async () => ({ data: { id: 33, slug: 'app-33' } }),
    })
    expect(deployment.id).toBe(33)
  })

  test('nothing found after a lost answer reports the original failure', async () => {
    let lookups = 0
    await expect(
      deployUploadedSource({
        ...base,
        attempts: 3,
        upload: async () => {
          throw new TypeError('fetch failed: socket hang up')
        },
        lookup: async () => {
          lookups++
          return {}
        },
      })
    ).rejects.toThrow('socket hang up')
    expect(lookups).toBe(3)
  })

  test('a refusal from the server is final and not looked up', async () => {
    let lookups = 0
    await expect(
      deployUploadedSource({
        ...base,
        upload: async () => ({ error: { title: 'Invalid ZIP Archive' }, response: { status: 400 } }),
        lookup: async () => {
          lookups++
          return {}
        },
      })
    ).rejects.toThrow('Invalid ZIP Archive')
    expect(lookups).toBe(0)
  })

  test('a lookup that never answers is abandoned at its deadline and the next one is tried', async () => {
    const aborted: boolean[] = []
    let lookups = 0
    const deployment = await deployUploadedSource({
      ...base,
      lookupTimeoutMs: 20,
      upload: async () => {
        throw new Error('socket hang up')
      },
      lookup: async (_path, signal) => {
        lookups++
        if (lookups === 1) {
          // Silent: never settles, whatever the signal says.
          signal.addEventListener('abort', () => aborted.push(true))
          return new Promise(() => {})
        }
        return { data: { id: 51, slug: 'app-51' } }
      },
    })
    expect(deployment).toEqual({ id: 51, slug: 'app-51' })
    expect(lookups).toBe(2)
    expect(aborted).toEqual([true])
  })

  test('a recovered deployment that already failed is reported as failed, not running', async () => {
    const deployment = await deployUploadedSource({
      ...base,
      upload: async () => {
        throw new TypeError('fetch failed: socket hang up')
      },
      lookup: async () => ({ data: { id: 34, slug: 'app-34', state: 'failed' } }),
    })
    expect(deployment.state).toBe('failed')
    expect(deploymentEndedUnsuccessfully(deployment)).toBe(true)
    expect(deploymentEndedUnsuccessfully({ id: 35, slug: 'app-35', state: 'pending' })).toBe(false)
    expect(deploymentEndedUnsuccessfully({ id: 36, slug: 'app-36' })).toBe(false)
  })

  test('a failed upload whose deployment the lookup finds failed keeps the server\'s reason', async () => {
    const problem = {
      title: 'Service Provisioning Failed',
      detail: 'Service 41 (postgres-main) failed to start: container exited with code 1',
      status: 500,
    }
    const deployment = await deployUploadedSource({
      ...base,
      upload: async () => ({ error: problem, response: { status: 500 } }),
      lookup: async () => ({ data: { id: 37, slug: 'app-37', state: 'failed' } }),
    })
    expect(deployment.state).toBe('failed')
    expect(deployment.failureDetail).toBe(problem.detail)

    // A deployment the lookup finds still running is not explained by the
    // upload's error: it started.
    const running = await deployUploadedSource({
      ...base,
      upload: async () => ({ error: problem, response: { status: 500 } }),
      lookup: async () => ({ data: { id: 38, slug: 'app-38', state: 'pending' } }),
    })
    expect(running.failureDetail).toBeUndefined()

    // A lost answer carries no Problem to report.
    const lost = await deployUploadedSource({
      ...base,
      upload: async () => {
        throw new TypeError('fetch failed: socket hang up')
      },
      lookup: async () => ({ data: { id: 39, slug: 'app-39', state: 'failed' } }),
    })
    expect(lost.failureDetail).toBeUndefined()
  })

  test('an outcome no lookup could learn is unknown, so nothing it may have created is removed', async () => {
    const outcome = deployUploadedSource({
      ...base,
      attempts: 2,
      upload: async () => {
        throw new TypeError('fetch failed: socket hang up')
      },
      lookup: async () => ({ response: { status: 502 } }),
    })
    await expect(outcome).rejects.toBeInstanceOf(UploadOutcomeUnknownError)
    await expect(outcome).rejects.toThrow('socket hang up')
  })

  test('a lookup 404 is not a failure: the upload may still commit, so its project is kept', async () => {
    // A proxy answered 502 while the server was still validating the archive.
    // Every lookup runs before that upload commits, so each one is a 404, and
    // the deployment appears right after the last one.
    let committed = false
    const lookups: number[] = []
    const outcome = deployUploadedSource({
      ...base,
      attempts: 3,
      upload: async () => ({ error: { title: 'Bad Gateway' }, response: { status: 502 } }),
      lookup: async () => {
        lookups.push(lookups.length)
        if (lookups.length === 3) committed = true
        return { response: { status: 404 } }
      },
    })
    await expect(outcome).rejects.toBeInstanceOf(UploadOutcomeUnknownError)
    await expect(outcome).rejects.toThrow('may still start one')
    expect(lookups).toHaveLength(3)
    expect(committed).toBe(true)

    const error = await outcome.catch((caught: unknown) => caught)
    const removed: number[] = []
    await removeIncompleteProject(9, error, async (id) => {
      removed.push(id)
      return {}
    })
    expect(removed).toEqual([])
  })

  test('when every lookup times out the original upload error is reported', async () => {
    await expect(
      deployUploadedSource({
        ...base,
        attempts: 2,
        lookupTimeoutMs: 10,
        upload: async () => {
          throw new Error('socket hang up')
        },
        lookup: () => new Promise(() => {}),
      })
    ).rejects.toBeInstanceOf(UploadOutcomeUnknownError)
  })
})

describe('the project a failed drop created', () => {
  test('is kept when the upload may have started a deployment in it', async () => {
    const removed: number[] = []
    await removeIncompleteProject(
      9,
      new UploadOutcomeUnknownError('attempt-1', new Error('socket hang up')),
      async (id) => {
        removed.push(id)
        return {}
      }
    )
    expect(removed).toEqual([])
  })

  test('is removed when the drop failed for any other reason', async () => {
    const removed: number[] = []
    await removeIncompleteProject(9, new Error('Invalid ZIP Archive'), async (id) => {
      removed.push(id)
      return {}
    })
    expect(removed).toEqual([9])
  })
})
