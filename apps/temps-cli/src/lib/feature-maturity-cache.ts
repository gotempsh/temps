// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What each server last said about its feature maturity, in a file per server
 * under `~/.temps/feature-maturity/`, so that the notice before a beta command
 * costs a request a day instead of one per command. Every problem with a file
 * (unreadable, damaged, read-only home) means "not remembered", never an error.
 */

import { createHash } from 'node:crypto'
import { mkdir, readdir, rename, rm, stat, writeFile } from 'node:fs/promises'
import { dirname, join } from 'node:path'
import type { FeatureMaturity } from '../api/types.gen.js'
import { readJsonObject } from './json-edit.js'

/** How long an answer is used: a server that is upgraded may label its features anew. */
export const REMEMBER_MS = 24 * 60 * 60 * 1000
/** Servers kept, newest first, so CI against ever new servers does not fill the directory. */
export const MAX_SERVERS = 20

interface Remembered {
  fetchedAt: number
  features: FeatureMaturity[]
}

/**
 * The file of one server, named by a hash of its address without the
 * credentials or query it may carry. A file each, so commands that run at the
 * same time against two servers cannot undo each other's answer. Nothing
 * without a home directory: a command must not write where it was started.
 */
export function maturityCachePath(apiUrl: string): string | undefined {
  const home = process.env.HOME || process.env.USERPROFILE
  if (!home) return undefined
  const { origin, pathname } = new URL(apiUrl)
  const server = createHash('sha256').update(`${origin}${pathname.replace(/\/+$/, '')}`).digest('hex')
  return join(home, '.temps', 'feature-maturity', `${server}.json`)
}

function isFeature(value: unknown): value is FeatureMaturity {
  if (typeof value !== 'object' || value === null) return false
  const fields = value as Record<string, unknown>
  return ['key', 'maturity', 'reason', 'docs_path'].every((field) => typeof fields[field] === 'string')
}

async function readRemembered(path: string, now: number): Promise<Remembered | undefined> {
  try {
    // Refuses a file too large to be one of ours instead of loading it.
    const { fetchedAt, features } = await readJsonObject(path, 'Feature maturity')
    if (typeof fetchedAt !== 'number' || !Array.isArray(features) || !features.every(isFeature)) return undefined
    // A time still to come is a clock that was set back: not to be trusted.
    const age = now - fetchedAt
    return age >= 0 && age < REMEMBER_MS ? { fetchedAt, features } : undefined
  } catch {
    return undefined
  }
}

/** What this server answered within the last day, if anything. */
export async function recallMaturity(apiUrl: string, now = Date.now()): Promise<FeatureMaturity[] | undefined> {
  const path = maturityCachePath(apiUrl)
  return path ? (await readRemembered(path, now))?.features : undefined
}

/** Keep what this server answered to a request made at `fetchedAt`, unless it is no registry. */
export async function rememberMaturity(apiUrl: string, registry: readonly unknown[], fetchedAt = Date.now()): Promise<void> {
  const path = maturityCachePath(apiUrl)
  if (!path || !registry.every(isFeature)) return
  // Written aside and renamed, so nobody reads half a file.
  const temporary = `${path}.${process.pid}.tmp`
  try {
    // A command that asked later may have been answered, and written, first.
    const current = await readRemembered(path, Date.now())
    if (current && current.fetchedAt > fetchedAt) return
    // A stable feature has no notice, so its absence says the same.
    const remembered: Remembered = { fetchedAt, features: registry.filter((feature) => feature.maturity !== 'stable') }
    await mkdir(dirname(path), { recursive: true })
    await writeFile(temporary, `${JSON.stringify(remembered, null, 2)}\n`, { mode: 0o600 })
    await rename(temporary, path)
    await forgetOldest(dirname(path))
  } catch {
    await rm(temporary, { force: true }).catch(() => undefined)
  }
}

async function forgetOldest(directory: string): Promise<void> {
  const names = await readdir(directory)
  if (names.length <= MAX_SERVERS) return
  const files = await Promise.all(names.map(async (name) => ({ name, writtenAt: (await stat(join(directory, name))).mtimeMs })))
  files.sort((a, b) => b.writtenAt - a.writtenAt)
  await Promise.all(files.slice(MAX_SERVERS).map(({ name }) => rm(join(directory, name), { force: true })))
}
