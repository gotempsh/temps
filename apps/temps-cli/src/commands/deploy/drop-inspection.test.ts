// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The archive presets are detected from is not the one that is deployed, so
 * the server must find the same things in both.
 */

import { afterEach, expect, test } from 'bun:test'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { inflateRawSync } from 'node:zlib'
import { zipDirectory } from './drop.js'
import { isManifest, MANIFEST_EXTENSIONS, MANIFEST_NAMES } from './drop-inspection.js'

const directories: string[] = []
afterEach(() => {
  for (const directory of directories.splice(0)) rmSync(directory, { recursive: true, force: true })
})

function tree(files: Record<string, string | Uint8Array>): string {
  const root = mkdtempSync(join(tmpdir(), 'temps-drop-inspection-'))
  directories.push(root)
  for (const [path, content] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true })
    writeFileSync(join(root, path), content)
  }
  return root
}

/** What the server gets to see of an archive: every entry's name, mode and contents, in order. */
async function entriesOf(archive: Blob): Promise<{ name: string; mode: number; text: string }[]> {
  const zip = Buffer.from(await archive.arrayBuffer())
  const end = zip.lastIndexOf(Buffer.from('PK\x05\x06', 'latin1'))
  const entries = []
  let at = zip.readUInt32LE(end + 16)
  for (let left = zip.readUInt16LE(end + 10); left > 0; left--) {
    const [compressed, nameLength, local] = [zip.readUInt32LE(at + 20), zip.readUInt16LE(at + 28), zip.readUInt32LE(at + 42)]
    const start = local + 30 + zip.readUInt16LE(local + 26) + zip.readUInt16LE(local + 28)
    const data = zip.subarray(start, start + compressed)
    entries.push({
      name: zip.toString('utf8', at + 46, at + 46 + nameLength),
      mode: zip.readUInt32LE(at + 38) >>> 16,
      text: (zip.readUInt16LE(at + 10) === 8 ? inflateRawSync(data) : data).toString('utf8'),
    })
    at += 46 + nameLength
  }
  return entries
}

test('has the entries of the full archive in the same order, with the contents of the manifests only', async () => {
  const root = tree({
    'package.json': '{"workspaces":["apps/*"]}',
    'apps/api/Api.csproj': '<Project/>',
    'apps/web/package.json': '{"dependencies":{"next":"1"}}',
    'apps/web/src/index.js': 'console.log(1)',
    'deep/a/b/c/d/go.mod': 'module deep',
    'Dockerfile': 'FROM node',
    'photo.bin': new Uint8Array(300_000),
  })
  const { archive, inspection, cleanup } = await zipDirectory(root)
  try {
    const full = await entriesOf(archive)
    expect(full).toHaveLength(7)
    expect(await entriesOf(inspection)).toEqual(
      full.map((entry) => ({ ...entry, text: isManifest(entry.name) ? entry.text : '' }))
    )
    expect(full.filter((entry) => isManifest(entry.name)).map((entry) => entry.name)).toEqual([
      'apps/api/Api.csproj',
      'apps/web/package.json',
      'deep/a/b/c/d/go.mod',
      'package.json',
    ])
    expect(inspection.size).toBeLessThan(2_000)
  } finally {
    cleanup()
  }
})

test('neither archive names or contains a file that is left out', async () => {
  const root = tree({
    'package.json': '{}',
    '.gitignore': 'private/\n',
    '.env': 'TOKEN=left-out-value',
    '.env.production': 'TOKEN=left-out-value',
    'server.key': 'left-out-value',
    'cert.pem': 'left-out-value',
    'credentials.json': 'left-out-value',
    'private/package.json': '{"name":"left-out-value"}',
    'node_modules/pkg/package.json': '{"name":"left-out-value"}',
    '.git/config': 'left-out-value',
  })
  const { archive, inspection, cleanup } = await zipDirectory(root)
  try {
    for (const sent of [archive, inspection]) {
      const entries = await entriesOf(sent)
      expect(entries.map((entry) => entry.name)).toEqual(['.gitignore', 'package.json'])
      expect(JSON.stringify(entries)).not.toContain('left-out-value')
    }
  } finally {
    cleanup()
  }
})

test('is the full archive when the manifests are larger than the server accepts', async () => {
  const manifest = '#'.repeat(1_000_000)
  const files = Object.fromEntries(Array.from({ length: 17 }, (_, i) => [`s${i}/requirements.txt`, manifest]))
  const { archive, inspection, cleanup } = await zipDirectory(tree(files))
  try {
    expect(inspection).toBe(archive)
  } finally {
    cleanup()
  }
}, 30_000)

const handlers = join(import.meta.dir, '../../../../../crates/temps-projects/src/handlers/handlers.rs')

test.skipIf(!existsSync(handlers))('keeps the contents of every file the server reads', () => {
  const source = readFileSync(handlers, 'utf8')
  const start = source.indexOf('let should_read =', source.indexOf('fn inspect_zip_archive'))
  const condition = source.slice(start, source.indexOf(';', start))
  const names = [...condition.matchAll(/"([^"]+)"/g)].map((match) => match[1]!)
  // When this fails, the server reads other files than before: list them in
  // drop-inspection.ts, or `temps drop` detects presets without them.
  expect(names.sort()).toEqual([...MANIFEST_NAMES, ...MANIFEST_EXTENSIONS].sort())
})
