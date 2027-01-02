// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { createZip, type ZipEntry } from '../../lib/zip.js'

/**
 * The files whose contents `POST /drop/inspect` reads to detect presets
 * (`inspect_zip_archive` in `crates/temps-projects/src/handlers/handlers.rs`;
 * `drop-inspection.test.ts` fails when the two lists differ). Of every other
 * file it only looks at the name and mode.
 */
export const MANIFEST_NAMES = [
  'package.json',
  'Gemfile',
  'composer.json',
  'requirements.txt',
  'pyproject.toml',
  'Cargo.toml',
  'go.mod',
  'pom.xml',
  'build.gradle',
]
export const MANIFEST_EXTENSIONS = ['.csproj']

/** The server refuses an archive whose manifests are larger than this together. */
const MAX_MANIFEST_BYTES = 16 * 1024 * 1024

/**
 * Whether the server may read the contents of `path`. In any directory: a
 * server only looks where an application can be, but older ones look everywhere.
 */
export function isManifest(path: string): boolean {
  // The server takes a backslash in a name for a separator.
  const name = path.split(/[\\/]/).pop() ?? ''
  return MANIFEST_NAMES.includes(name) || MANIFEST_EXTENSIONS.some((end) => name.endsWith(end))
}

/**
 * The archive to detect presets from, in place of the whole source: the same
 * entries in the same order, where every file but the manifests is empty. The
 * server answers the same for it, refusals included.
 */
export class InspectionArchive {
  private readonly entries: (Omit<ZipEntry, 'data'> & { chunks: Buffer[] })[] = []
  private manifestBytes = 0

  /** Add a file. What is returned, if anything, takes its contents. */
  add(entry: Omit<ZipEntry, 'data'>): ((chunk: Buffer) => void) | undefined {
    const chunks: Buffer[] = []
    this.entries.push({ ...entry, chunks })
    if (!isManifest(entry.name)) return undefined
    return (chunk) => {
      this.manifestBytes += chunk.length
      if (this.manifestBytes <= MAX_MANIFEST_BYTES) chunks.push(chunk)
    }
  }

  /** The archive, or `undefined` when its manifests are too large to hold in memory. */
  build(): Blob | undefined {
    if (this.manifestBytes > MAX_MANIFEST_BYTES) return undefined
    const zip = createZip(this.entries.map(({ chunks, ...entry }) => ({ ...entry, data: Buffer.concat(chunks) })))
    return new Blob([new Uint8Array(zip)])
  }
}
