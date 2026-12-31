// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Reads the repository's `CHANGELOG.md` into the release notes the console
 * shows on its "What's new" page.
 *
 * The web build runs this (`rsbuild.config.ts`) and bundles the result, so
 * the notes are the ones of the build that is running: they need no network,
 * and an instance that cannot reach GitHub still says what changed in it.
 *
 * Nothing here may import from the application: the build configuration
 * loads this file before any alias or bundler is set up.
 */

/** The sections of a release an operator reads, in the order shown. */
export const CHANGE_KINDS = [
  'added',
  'changed',
  'security',
  'performance',
  'fixed',
] as const

export type ChangeKind = (typeof CHANGE_KINDS)[number]

export interface ChangeEntry {
  /** The change in one line, without its scope or pull request link. */
  text: string
  /** The Conventional Commit scopes it was filed under, e.g. `['otel', 'web']`. */
  scopes: string[]
  /** The pull request that made it, when the line names one. */
  pr?: number
  /** Whether upgrading past it needs the operator to change something. */
  breaking?: boolean
}

export interface ReleaseNotes {
  /** Version without the leading `v`, e.g. `0.1.0-beta.70`. */
  version: string
  /** Release day as `YYYY-MM-DD`. */
  date: string
  changes: Partial<Record<ChangeKind, ChangeEntry[]>>
}

/** `### Heading` in the changelog → the kind it is shown as. */
const KIND_BY_HEADING: Record<string, ChangeKind> = {
  added: 'added',
  changed: 'changed',
  removed: 'changed',
  deprecated: 'changed',
  security: 'security',
  performance: 'performance',
  fixed: 'fixed',
}

/**
 * Scopes that describe work on the repository, not on what an operator runs.
 * A feature commit filed under one of them is not a feature of the product.
 */
const INTERNAL_SCOPES: ReadonlySet<string> = new Set([
  'adr',
  'build',
  'changelog',
  'ci',
  'daemon-images',
  'deps',
  'deps-dev',
  'docs',
  'e2e',
  'evals',
  'infra',
  'readme',
  'release',
  'review',
  'scenarios',
  'telemetry-api',
  'typos',
])

const RELEASE_HEADING = /^## \[([^\]]+)\](?: - (\d{4}-\d{2}-\d{2}))?\s*$/
const SECTION_HEADING = /^### (.+?)\s*$/
const SCOPE_PREFIX = /^\*\*([^*]+):\*\*\s*/
// `([#12](https://…/issues/12))` as git-cliff writes it, or a bare `(#12)`.
const PR_LINK = /\s*\(\[#(\d+)\]\([^)]*\)\)|\s*\(#(\d+)\)/g
const BREAKING_MARK = /\s*\[\*\*BREAKING\*\*\]/

function parseEntry(line: string): ChangeEntry | null {
  let text = line.slice(2).trim()
  if (!text) return null

  let scopes: string[] = []
  const scope = SCOPE_PREFIX.exec(text)
  if (scope) {
    scopes = scope[1]
      .split(',')
      .map((part) => part.trim().toLowerCase())
      .filter(Boolean)
    text = text.slice(scope[0].length)
  }

  let pr: number | undefined
  text = text.replace(PR_LINK, (_match, linked?: string, bare?: string) => {
    pr = Number(linked ?? bare)
    return ''
  })

  const breaking = BREAKING_MARK.test(text)
  if (breaking) text = text.replace(BREAKING_MARK, '')

  text = text.trim()
  if (!text) return null
  return {
    text,
    scopes,
    ...(pr === undefined ? {} : { pr }),
    ...(breaking ? { breaking: true } : {}),
  }
}

/**
 * Every release in a Keep a Changelog document, newest first as written.
 * Sections the console does not show (documentation, tests, CI, refactors)
 * are skipped, and so is an `[Unreleased]` block: it is not a release.
 */
export function parseChangelog(markdown: string): ReleaseNotes[] {
  const releases: ReleaseNotes[] = []
  let release: ReleaseNotes | null = null
  let kind: ChangeKind | null = null

  for (const line of markdown.split(/\r?\n/)) {
    const heading = RELEASE_HEADING.exec(line)
    if (heading) {
      kind = null
      // A release without a date is `[Unreleased]` or a malformed heading.
      release = heading[2]
        ? {
            version: heading[1].replace(/^v/, ''),
            date: heading[2],
            changes: {},
          }
        : null
      if (release) releases.push(release)
      continue
    }
    const section = SECTION_HEADING.exec(line)
    if (section) {
      kind = KIND_BY_HEADING[section[1].toLowerCase()] ?? null
      continue
    }
    if (!release || !kind || !line.startsWith('- ')) continue
    const entry = parseEntry(line)
    if (!entry) continue
    ;(release.changes[kind] ??= []).push(entry)
  }
  return releases
}

function isInternal(entry: ChangeEntry): boolean {
  return (
    entry.scopes.length > 0 &&
    entry.scopes.every((scope) => INTERNAL_SCOPES.has(scope))
  )
}

/** How many releases the console bundles; older ones are on GitHub. */
export const BUNDLED_RELEASE_LIMIT = 5

/**
 * The newest `limit` releases that have something to show, without the
 * entries about the repository's own upkeep.
 */
export function selectReleaseNotes(
  releases: readonly ReleaseNotes[],
  limit: number = BUNDLED_RELEASE_LIMIT
): ReleaseNotes[] {
  const selected: ReleaseNotes[] = []
  for (const release of releases) {
    if (selected.length >= limit) break
    const changes: ReleaseNotes['changes'] = {}
    for (const kind of CHANGE_KINDS) {
      const entries = (release.changes[kind] ?? []).filter(
        (entry) => !isInternal(entry)
      )
      if (entries.length > 0) changes[kind] = entries
    }
    if (Object.keys(changes).length === 0) continue
    selected.push({ ...release, changes })
  }
  return selected
}

/** How many changes of `kind` a release has. */
export function changeCount(release: ReleaseNotes, kind: ChangeKind): number {
  return release.changes[kind]?.length ?? 0
}
