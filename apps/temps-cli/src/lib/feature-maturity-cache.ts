// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What each server last said about its feature maturity, in
 * `~/.temps/feature-maturity/`, so that the notice before a beta command costs a
 * request a day instead of one per command. Every problem with a file
 * (unreadable, damaged, read-only home) means "not remembered", never an error.
 *
 * Each answer is a file of its own, named `<server>-<when it was asked for>.json`,
 * and the newest one counts. No file is ever replaced, so commands that run at
 * the same time need no lock: one that finishes late only adds an older file.
 */

import { createHash } from 'node:crypto'
import { mkdir, readdir, rename, rm, writeFile } from 'node:fs/promises'
import { join } from 'node:path'
import type { FeatureMaturity } from '../api/types.gen.js'
import { readJsonObject } from './json-edit.js'

/** How long an answer is used: a server that is upgraded may label its features anew. */
export const REMEMBER_MS = 24 * 60 * 60 * 1000
/** Servers kept, newest first, so CI against ever new servers does not fill the directory. */
export const MAX_SERVERS = 20

/** Nothing without a home directory: a command must not write where it was started. */
export function maturityCacheDirectory(): string | undefined {
  const home = process.env.HOME || process.env.USERPROFILE
  return home ? join(home, '.temps', 'feature-maturity') : undefined
}

/** A hash of the server's address, without the credentials or query it may carry. */
function serverKey(apiUrl: string): string {
  const { origin, pathname } = new URL(apiUrl)
  return createHash('sha256').update(`${origin}${pathname.replace(/\/+$/, '')}`).digest('hex')
}

function isFeature(value: unknown): value is FeatureMaturity {
  if (typeof value !== 'object' || value === null) return false
  const fields = value as Record<string, unknown>
  return ['key', 'maturity', 'reason', 'docs_path'].every((field) => typeof fields[field] === 'string')
}

interface Answer {
  name: string
  server: string
  askedAt: number
  /** Still being written, or left by a command that was killed. */
  unfinished: boolean
}

/** Every answer in the directory, newest first. Files that are not ours are left out. */
async function listAnswers(directory: string): Promise<Answer[]> {
  return (await readdir(directory))
    .flatMap((name) => {
      const [, server, askedAt, temporary] = /^([0-9a-f]{64})-(\d{1,15})\.json(\.\d+\.tmp)?$/.exec(name) ?? []
      return server ? [{ name, server, askedAt: Number(askedAt), unfinished: temporary !== undefined }] : []
    })
    .sort((a, b) => b.askedAt - a.askedAt)
}

/** From the last day. A time still to come is a clock that was set back: not to be trusted. */
function isCurrent({ askedAt }: Answer, now: number): boolean {
  return askedAt <= now && now - askedAt < REMEMBER_MS
}

/** What this server answered within the last day, if anything. */
export async function recallMaturity(apiUrl: string, now = Date.now()): Promise<FeatureMaturity[] | undefined> {
  const directory = maturityCacheDirectory()
  if (!directory) return undefined
  const server = serverKey(apiUrl)
  try {
    const newest = (await listAnswers(directory)).find((answer) => answer.server === server && !answer.unfinished && isCurrent(answer, now))
    if (!newest) return undefined
    // Refuses a file too large to be one of ours instead of loading it.
    const { features } = await readJsonObject(join(directory, newest.name), 'Feature maturity')
    return Array.isArray(features) && features.every(isFeature) ? features : undefined
  } catch {
    return undefined
  }
}

/** Keep what this server answered to a request made at `askedAt`, unless it is no registry. */
export async function rememberMaturity(apiUrl: string, registry: readonly unknown[], askedAt = Date.now()): Promise<void> {
  const directory = maturityCacheDirectory()
  if (!directory || !registry.every(isFeature)) return
  const path = join(directory, `${serverKey(apiUrl)}-${askedAt}.json`)
  // Written aside and renamed, so nobody reads half a file.
  const temporary = `${path}.${process.pid}.tmp`
  try {
    await mkdir(directory, { recursive: true })
    // A stable feature has no notice, so its absence says the same.
    const features = registry.filter((feature) => feature.maturity !== 'stable')
    await writeFile(temporary, `${JSON.stringify({ features }, null, 2)}\n`, { mode: 0o600 })
    await rename(temporary, path)
    await forgetOld(directory)
  } catch {
    await rm(temporary, { force: true }).catch(() => undefined)
  }
}

/** Remove the answers a newer one made useless, those past their day, and the oldest servers over the limit. */
async function forgetOld(directory: string): Promise<void> {
  const answers = await listAnswers(directory)
  // Read after the listing, so an answer written meanwhile is not taken for one from the future.
  const now = Date.now()
  const kept = new Set<string>()
  const old = answers.filter((answer) => {
    if (!isCurrent(answer, now)) return true
    if (answer.unfinished) return false
    if (kept.has(answer.server) || kept.size >= MAX_SERVERS) return true
    kept.add(answer.server)
    return false
  })
  await Promise.all(old.map(({ name }) => rm(join(directory, name), { force: true })))
}
