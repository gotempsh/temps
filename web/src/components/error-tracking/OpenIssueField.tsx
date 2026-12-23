// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Callout } from '@temps-sdk/ds'
import { Link } from 'react-router'
import { getErrorSourceControlOptions } from '@/api/client/@tanstack/react-query.gen'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { RepositoryMissing } from './GroupIssues'

/** What the server said is missing, without a closing period. */
function reasonText(reason: string | null | undefined): string {
  return (reason ?? 'no repository is connected').trim().replace(/\.$/, '')
}

/**
 * An alert rule's "Open an issue" switch, with the repository it would open
 * issues in. Without one the switch cannot be turned on (it says what is
 * missing and links to the fix), but a rule that already opens issues can
 * still turn it off. The check never blocks saving.
 */
export function OpenIssueField({
  projectId,
  projectSlug,
  checked,
  onCheckedChange,
  onLeave,
}: {
  projectId: number
  projectSlug: string | undefined
  checked: boolean
  onCheckedChange: (checked: boolean) => void
  /** Keeps the form's input before following a link out of the form. */
  onLeave: () => void
}) {
  const status = useQuery({
    ...getErrorSourceControlOptions({ path: { project_id: projectId } }),
    staleTime: 60_000,
  })
  const missing = status.data !== undefined && !status.data.configured
  // Turning it on is pointless without a repository; turning it off is not.
  const inert = missing && !checked
  const template = (
    <Link
      className="underline"
      to={`/projects/${projectSlug}/errors/automation`}
      onClick={onLeave}
    >
      issue template
    </Link>
  )

  return (
    <div className="space-y-3 rounded-lg border p-3">
      <div className="flex items-center justify-between gap-4">
        <div className="space-y-1">
          <p className="text-sm font-medium">Open an issue</p>
          <div className="text-sm text-muted-foreground">
            {status.isPending ? (
              <Skeleton
                className="h-4 w-64"
                role="status"
                aria-label="Checking the repository"
              />
            ) : status.isError ? (
              'Could not check the repository. The rule saves; issues open once a repository is connected.'
            ) : status.data.configured && status.data.repository ? (
              <>
                Once per group, in{' '}
                <span className="font-mono text-foreground">
                  {status.data.repository}
                </span>
                , using the {template}.
              </>
            ) : (
              <>
                Once per group, in the repository connected to this project,
                using the {template}.
              </>
            )}
          </div>
        </div>
        <Switch
          checked={checked}
          aria-label="Open an issue when the rule fires"
          aria-disabled={inert || undefined}
          className={inert ? 'cursor-not-allowed opacity-50' : undefined}
          onCheckedChange={(next) => {
            if (inert) return
            onCheckedChange(next)
          }}
        />
      </div>
      {missing && !checked && (
        <RepositoryMissing
          status={status.data}
          example="With a repository connected, a new error opens an issue there once, with its stack and a link back."
          onLeave={onLeave}
        />
      )}
      {missing && checked && (
        <Callout tone="warning">
          This rule cannot open issues: {reasonText(status.data.reason)}. It
          still notifies.
        </Callout>
      )}
    </div>
  )
}
