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

async function archiveEntries(data: Buffer): Promise<string[]> {
  const directory = await fixtureDirectory()
  const path = join(directory, 'archive.zip')
  await writeFile(path, data)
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
      const archiveText = archive.data.toString('latin1')
      expect(archiveText).toContain('index.html')
      expect(archiveText).not.toContain('.env')
      expect(archiveText).not.toContain('server.key')
      expect(archiveText).not.toContain('.git/config')
      expect(archiveText).not.toContain('node_modules')
    } finally {
      await archive.cleanup()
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
      expect(await archiveEntries(archive.data)).toEqual([
        '.gitignore', '.tempsignore', 'index.html', 'keep.log', 'src/app.js',
        'web/.gitignore', 'web/page.html',
      ])
      expect(archive.skipped).toEqual(['debug.log', 'evidence.txt', 'local-data/', 'web/tmp/'])
      expect(describeSkipped(archive.skipped)).toContain('local-data/')
    } finally {
      await archive.cleanup()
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
  })

  test('picks the first candidate when creating a project', () => {
    const candidates = [candidate('web', 'nextjs'), candidate('api', 'docker-compose')]
    expect(selectCandidate(candidates, {})?.directory).toBe('web')
  })

  test('prefers the existing project build directory over detection order', () => {
    const candidates = [candidate('web', 'nextjs'), candidate('api', 'docker-compose')]
    expect(selectCandidate(candidates, {}, './api')?.directory).toBe('api')
    // No candidate matches the stored directory — fall back rather than fail.
    expect(selectCandidate(candidates, {}, 'gone')?.directory).toBe('web')
  })

  test('explicit --preset/--directory still win over the existing directory', () => {
    const candidates = [candidate('web', 'nextjs'), candidate('api', 'docker-compose')]
    expect(selectCandidate(candidates, { preset: 'nextjs' }, 'api')?.directory).toBe('web')
    expect(selectCandidate(candidates, { directory: 'web' }, 'api')?.directory).toBe('web')
    expect(selectCandidate(candidates, { preset: 'astro' }, 'api')).toBeUndefined()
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
