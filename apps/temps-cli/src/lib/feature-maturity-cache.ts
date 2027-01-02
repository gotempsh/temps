// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What each server last said about its feature maturity, in
 * `~/.temps/feature-maturity.json`, so that the notice before a beta command
 * costs a request a day instead of one per command. Every problem with the file
 * (unreadable, damaged, read-only home) means "not remembered", never an error.
 */

import { mkdir, readFile, rename, rm, writeFile } from 'node:fs/promises'
import { dirname } from 'node:path'
import type { FeatureMaturity } from '../api/types.gen.js'

/** How long an answer is used: a server that is upgraded may label its features anew. */
export const REMEMBER_MS = 24 * 60 * 60 * 1000
/** Servers kept, newest first, so a file written by CI against ever new servers stays small. */
export const MAX_SERVERS = 20

interface Remembered {
  fetchedAt: number
  features: FeatureMaturity[]
}

/** Nothing without a home directory: a command must not write where it was started. */
export function maturityCachePath(): string | undefined {
  const home = process.env.HOME || process.env.USERPROFILE
  return home ? `${home}/.temps/feature-maturity.json` : undefined
}

/** The server's address, without credentials or query it may carry. */
function serverKey(apiUrl: string): string {
  const { origin, pathname } = new URL(apiUrl)
  return `${origin}${pathname.replace(/\/+$/, '')}`
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isFeature(value: unknown): value is FeatureMaturity {
  return isRecord(value) && ['key', 'maturity', 'reason', 'docs_path'].every((field) => typeof value[field] === 'string')
}

async function readCache(now: number): Promise<Map<string, Remembered>> {
  const servers = new Map<string, Remembered>()
  const path = maturityCachePath()
  if (!path) return servers
  try {
    const parsed: unknown = JSON.parse(await readFile(path, 'utf-8'))
    if (!isRecord(parsed)) return servers
    for (const [server, entry] of Object.entries(parsed)) {
      if (!isRecord(entry) || typeof entry.fetchedAt !== 'number' || !Array.isArray(entry.features)) continue
      // A time still to come is a clock that was set back: not to be trusted.
      const age = now - entry.fetchedAt
      if (age < 0 || age >= REMEMBER_MS || !entry.features.every(isFeature)) continue
      servers.set(server, { fetchedAt: entry.fetchedAt, features: entry.features })
    }
  } catch {
    // Not there yet, or not readable.
  }
  return servers
}

/** What this server answered within the last day, if anything. */
export async function recallMaturity(apiUrl: string, now = Date.now()): Promise<FeatureMaturity[] | undefined> {
  return (await readCache(now)).get(serverKey(apiUrl))?.features
}

export async function rememberMaturity(apiUrl: string, registry: readonly FeatureMaturity[], now = Date.now()): Promise<void> {
  const path = maturityCachePath()
  if (!path) return
  // Commands run at the same time each write a file of their own and the last
  // rename wins, so nobody reads half of one.
  const temporary = `${path}.${process.pid}.tmp`
  try {
    const servers = await readCache(now)
    // A stable feature has no notice, so its absence says the same.
    servers.set(serverKey(apiUrl), { fetchedAt: now, features: registry.filter((feature) => feature.maturity !== 'stable') })
    const newest = [...servers].sort(([, a], [, b]) => b.fetchedAt - a.fetchedAt).slice(0, MAX_SERVERS)
    await mkdir(dirname(path), { recursive: true })
    await writeFile(temporary, `${JSON.stringify(Object.fromEntries(newest), null, 2)}\n`, { mode: 0o600 })
    await rename(temporary, path)
  } catch {
    await rm(temporary, { force: true }).catch(() => undefined)
  }
}
