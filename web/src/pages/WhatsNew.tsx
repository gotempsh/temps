// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Callout, fmtDate } from '@temps-sdk/ds'
import { ArrowRight, ChevronRight, ExternalLink, Megaphone } from 'lucide-react'
import { useEffect, useState } from 'react'
import { Link } from 'react-router'
import { PageContainer, PageHeader } from '@/components/layout/PageContainer'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { EmptyState } from '@/components/ui/empty-state'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { groupByArea } from '@/lib/whats-new/areas'
import {
  CHANGE_KINDS,
  changeCount,
  type ChangeEntry,
  type ChangeKind,
  type ReleaseNotes,
} from '@/lib/whats-new/changelog'
import { bundledReleaseNotes } from '@/lib/whats-new/bundled'
import {
  RELEASES_URL,
  isRunningRelease,
  publishedVersion,
  pullRequestUrl,
  releaseUrl,
  unseenVersions,
} from '@/lib/whats-new/release-notes'
import { markSeenVersion, readSeenVersion } from '@/lib/whats-new/seen'

const PAGE_TITLE = "What's new"

/** Section titles, and the words the summary line counts each kind in. */
const KIND_LABEL: Record<
  ChangeKind,
  { title: string; one: string; many: string }
> = {
  added: { title: 'Added', one: 'added', many: 'added' },
  changed: { title: 'Changed', one: 'changed', many: 'changed' },
  security: {
    title: 'Security',
    one: 'security fix',
    many: 'security fixes',
  },
  performance: { title: 'Faster', one: 'faster', many: 'faster' },
  fixed: { title: 'Fixed', one: 'fix', many: 'fixes' },
}

/** Kinds read in full; the fixes of a release are a long list, kept folded. */
const OPEN_KINDS: readonly ChangeKind[] = [
  'added',
  'changed',
  'security',
  'performance',
]

function kindSummary(release: ReleaseNotes): string {
  return CHANGE_KINDS.flatMap((kind) => {
    const count = changeCount(release, kind)
    if (count === 0) return []
    const label = KIND_LABEL[kind]
    return [`${count} ${count === 1 ? label.one : label.many}`]
  }).join(' · ')
}

/** A change line, with what it wrote in backticks set as code. */
function ChangeText({ text }: { text: string }) {
  return (
    <>
      {text.split('`').map((part, index) =>
        index % 2 === 1 ? (
          <code
            key={index}
            className="rounded bg-muted px-1 py-0.5 font-mono text-[0.85em]"
          >
            {part}
          </code>
        ) : (
          <span key={index}>{part}</span>
        )
      )}
    </>
  )
}

function ChangeList({ entries }: { entries: readonly ChangeEntry[] }) {
  return (
    <ul className="space-y-1.5">
      {entries.map((entry, index) => (
        <li
          key={`${entry.pr ?? 'x'}-${index}`}
          className="flex gap-2 text-sm [overflow-wrap:anywhere]"
        >
          <span
            aria-hidden="true"
            className="mt-2 size-1 shrink-0 rounded-full bg-muted-foreground/60"
          />
          <span className="min-w-0">
            <ChangeText text={entry.text} />
            {entry.breaking && (
              <Badge variant="warning-subtle" className="ml-2 align-middle">
                Breaking
              </Badge>
            )}
            {entry.pr !== undefined && (
              <a
                href={pullRequestUrl(entry.pr)}
                target="_blank"
                rel="noreferrer"
                aria-label={`Pull request ${entry.pr} (opens in a new tab)`}
                className="ml-2 whitespace-nowrap font-mono text-xs text-muted-foreground underline underline-offset-2 hover:text-foreground"
              >
                #{entry.pr}
              </a>
            )}
          </span>
        </li>
      ))}
    </ul>
  )
}

/** The changes of one kind, by the part of the product they belong to. */
function AreaGroups({ entries }: { entries: readonly ChangeEntry[] }) {
  return (
    <div className="space-y-5">
      {groupByArea(entries).map(({ area, entries: areaEntries }) => (
        <div key={area.id} data-area={area.id} className="space-y-2">
          <div className="flex items-baseline justify-between gap-3">
            <h4 className="text-sm font-medium">
              {area.label}
              <span className="ml-2 font-normal tabular-nums text-muted-foreground">
                {areaEntries.length}
              </span>
            </h4>
            {area.href && area.linkLabel && (
              <Link
                to={area.href}
                aria-label={`Open ${area.linkLabel}`}
                className="inline-flex shrink-0 items-center gap-1 text-sm text-primary hover:text-primary/80"
              >
                {area.linkLabel}
                <ArrowRight aria-hidden="true" className="size-3.5" />
              </Link>
            )}
          </div>
          <ChangeList entries={areaEntries} />
        </div>
      ))}
    </div>
  )
}

function ReleaseBody({ release }: { release: ReleaseNotes }) {
  const breaking = CHANGE_KINDS.flatMap((kind) =>
    (release.changes[kind] ?? []).filter((entry) => entry.breaking)
  )
  const fixed = release.changes.fixed ?? []
  return (
    <div className="space-y-6">
      {breaking.length > 0 && (
        <Callout tone="warning" title="Needs a change when you upgrade">
          <ChangeList entries={breaking} />
        </Callout>
      )}
      {OPEN_KINDS.map((kind) => {
        const entries = release.changes[kind]
        if (!entries) return null
        return (
          <div key={kind} data-kind={kind} className="space-y-3">
            <h3 className="text-xs font-semibold text-muted-foreground">
              {KIND_LABEL[kind].title}
            </h3>
            <AreaGroups entries={entries} />
          </div>
        )
      })}
      {fixed.length > 0 && (
        <details data-kind="fixed" className="group/fixed">
          <summary className="flex w-fit cursor-pointer list-none items-center gap-1.5 rounded-sm text-sm text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring [&::-webkit-details-marker]:hidden">
            <ChevronRight
              aria-hidden="true"
              className="size-4 shrink-0 group-open/fixed:rotate-90"
            />
            {fixed.length} {fixed.length === 1 ? 'fix' : 'fixes'}
          </summary>
          <div className="mt-4">
            <AreaGroups entries={fixed} />
          </div>
        </details>
      )}
    </div>
  )
}

function ReleaseSection({
  release,
  isNew,
  isRunning,
  defaultOpen,
}: {
  release: ReleaseNotes
  isNew: boolean
  isRunning: boolean
  defaultOpen: boolean
}) {
  const headingId = `release-${release.version}`
  return (
    <section
      aria-labelledby={headingId}
      data-release={release.version}
      // The page is as wide as the console; the notes keep a reading width.
      className="max-w-4xl space-y-4 border-t pt-6 first:border-t-0 first:pt-0"
    >
      <div className="flex flex-col gap-2 sm:flex-row sm:items-start sm:justify-between">
        <div className="min-w-0 space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <h2
              id={headingId}
              className="font-mono text-lg font-semibold [overflow-wrap:anywhere]"
            >
              v{release.version}
            </h2>
            {isNew && <Badge>New</Badge>}
            {isRunning && <Badge variant="secondary">Running</Badge>}
          </div>
          <p className="text-sm text-muted-foreground">
            {fmtDate(`${release.date}T00:00:00`)} · {kindSummary(release)}
          </p>
        </div>
        <a
          href={releaseUrl(release.version)}
          target="_blank"
          rel="noreferrer"
          aria-label={`Release page of v${release.version} (opens in a new tab)`}
          className="inline-flex shrink-0 items-center gap-1 text-sm text-primary hover:text-primary/80"
        >
          Release page
          <ExternalLink aria-hidden="true" className="size-3.5" />
        </a>
      </div>
      {/* An older release the reader has already seen stays folded, so the
          page opens on what changed and not on five releases of it. */}
      {defaultOpen ? (
        <ReleaseBody release={release} />
      ) : (
        <details className="group/release">
          <summary className="flex w-fit cursor-pointer list-none items-center gap-1.5 rounded-sm text-sm text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring [&::-webkit-details-marker]:hidden">
            <ChevronRight
              aria-hidden="true"
              className="size-4 shrink-0 group-open/release:rotate-90"
            />
            Show changes
          </summary>
          <div className="mt-4">
            <ReleaseBody release={release} />
          </div>
        </details>
      )}
    </section>
  )
}

/**
 * Said above the notes when the build that is running is not one of the
 * releases they cover. The changelog is written when a release is cut, so a
 * nightly carries the notes of the release before it; what the nightly
 * itself changed is on its own release page.
 */
function RunningBuildNote({
  releases,
  runningVersion,
}: {
  releases: readonly ReleaseNotes[]
  runningVersion: string | undefined
}) {
  const version = publishedVersion(runningVersion)
  if (
    !version ||
    releases.some((release) => isRunningRelease(release, runningVersion))
  )
    return null
  return (
    <p data-running-build="" className="text-sm text-muted-foreground">
      This server runs <span className="font-mono">v{version}</span>, which is
      newer than these notes.{' '}
      <a
        href={releaseUrl(version)}
        target="_blank"
        rel="noreferrer"
        className="font-medium text-foreground underline underline-offset-4"
      >
        Its release page
        <span className="sr-only"> (opens in a new tab)</span>
      </a>{' '}
      lists what it changed.
    </p>
  )
}

/**
 * The release notes of this build, by the part of the product each change
 * belongs to, each part linking to where it is used.
 *
 * `releases` and `runningVersion` default to what the build bundled; they
 * are parameters so a test can render a page of its own.
 */
export function WhatsNew({
  releases = bundledReleaseNotes,
  runningVersion = import.meta.env.TEMPS_VERSION,
}: {
  releases?: readonly ReleaseNotes[]
  runningVersion?: string
}) {
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([{ label: PAGE_TITLE }])
  }, [setBreadcrumbs])
  usePageTitle(PAGE_TITLE)

  // What was unread when the page opened keeps its "New" badge for this
  // visit; opening the page is what marks it read, for the sidebar and the
  // next visit.
  const [unseen] = useState(() => unseenVersions(releases, readSeenVersion()))
  const latest = releases[0]?.version
  useEffect(() => {
    if (latest) markSeenVersion(latest)
  }, [latest])

  return (
    <PageContainer width="full" innerClassName="space-y-6 pb-6">
      <PageHeader
        title={PAGE_TITLE}
        actions={
          <Button asChild variant="outline" size="sm">
            <a href={RELEASES_URL} target="_blank" rel="noreferrer">
              All releases
              <ExternalLink aria-hidden="true" className="size-4" />
              <span className="sr-only">(opens in a new tab)</span>
            </a>
          </Button>
        }
      />
      {releases.length === 0 ? (
        <EmptyState
          size="compact"
          icon={Megaphone}
          title="No release notes in this build"
          description="This console was built without the changelog. Every release is listed on GitHub."
          action={
            <Button asChild variant="outline" size="sm">
              <a href={RELEASES_URL} target="_blank" rel="noreferrer">
                Open releases
              </a>
            </Button>
          }
        />
      ) : (
        <div className="space-y-6">
          <RunningBuildNote
            releases={releases}
            runningVersion={runningVersion}
          />
          {releases.map((release, index) => {
            const isNew = unseen.has(release.version)
            const isRunning = isRunningRelease(release, runningVersion)
            return (
              <ReleaseSection
                key={release.version}
                release={release}
                isNew={isNew}
                isRunning={isRunning}
                defaultOpen={index === 0 || isNew || isRunning}
              />
            )
          })}
        </div>
      )}
    </PageContainer>
  )
}
