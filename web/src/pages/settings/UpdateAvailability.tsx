// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReleaseComparison } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { ArrowUpCircle, CheckCircle2, Info, XCircle } from 'lucide-react'

/** What the last release check found for the tracked channel. */
export function UpdateAvailability({
  latestVersion,
  updateAvailable,
  comparison,
  currentVersion,
  releaseUrl,
  checked,
  error,
  canApply,
  onUpdate,
}: {
  latestVersion: string | null
  updateAvailable: boolean
  /** How the newest release relates to the running build; null before a check. */
  comparison: ReleaseComparison | null
  currentVersion: string | null
  releaseUrl: string | null
  checked: boolean
  error: string | null
  canApply: boolean
  onUpdate: () => void
}) {
  if (error) {
    return (
      <p className="flex gap-2 rounded border border-destructive/40 bg-destructive/10 p-2 text-sm text-destructive">
        <XCircle className="mt-0.5 h-4 w-4 shrink-0" />
        <span>{error}</span>
      </p>
    )
  }

  if (updateAvailable && latestVersion) {
    return (
      <div className="flex flex-col gap-3 rounded border border-blue-200 bg-blue-50/60 p-3 dark:border-blue-900/50 dark:bg-blue-950/20 sm:flex-row sm:items-center sm:justify-between">
        <p className="flex gap-2 text-sm text-blue-900 dark:text-blue-200">
          <ArrowUpCircle className="mt-0.5 h-4 w-4 shrink-0" />
          <span>
            <strong className="font-mono">{latestVersion}</strong> is available
            {currentVersion && (
              <>
                {' '}
                (you have <span className="font-mono">{currentVersion}</span>)
              </>
            )}
            {releaseUrl && (
              <>
                {' · '}
                <a
                  href={releaseUrl}
                  target="_blank"
                  rel="noreferrer"
                  className="underline underline-offset-2"
                >
                  Release notes
                </a>
              </>
            )}
          </span>
        </p>
        {canApply && (
          <Button onClick={onUpdate} className="shrink-0">
            Update now
          </Button>
        )}
      </div>
    )
  }

  // Not "up to date": nothing on this channel can be installed without a
  // downgrade, which an operator who expected a newer release needs to see.
  if (checked && comparison === 'ahead_of_channel' && latestVersion) {
    return (
      <p className="flex gap-2 text-sm text-muted-foreground">
        <Info className="mt-0.5 h-4 w-4 shrink-0" />
        <span className="[overflow-wrap:anywhere]">
          Running a newer build than this channel&apos;s newest release (
          <span className="font-mono">{latestVersion}</span>). Nothing to
          install from this channel.
        </span>
      </p>
    )
  }

  if (checked && comparison === 'undetermined' && latestVersion) {
    return (
      <p className="flex gap-2 text-sm text-muted-foreground">
        <Info className="mt-0.5 h-4 w-4 shrink-0" />
        <span className="[overflow-wrap:anywhere]">
          The newest release on this channel is{' '}
          <span className="font-mono">{latestVersion}</span>. It could not be
          established whether it is newer than this build, so it is not offered.
        </span>
      </p>
    )
  }

  // Distinguish "we asked and there is nothing" from "we haven't asked yet",
  // so a stale page never reads as a fresh all-clear.
  return (
    <p className="flex gap-2 text-sm text-muted-foreground">
      <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0" />
      <span>
        {checked
          ? `Up to date${latestVersion ? ` — the newest release on this channel is ${latestVersion}` : ''}.`
          : 'No newer release has been found. The server re-checks periodically, or check now.'}
      </span>
    </p>
  )
}
