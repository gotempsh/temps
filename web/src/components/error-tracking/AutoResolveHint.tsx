// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Callout } from '@temps-sdk/ds'
import { useState } from 'react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import {
  getErrorAutoResolveOptions,
  getErrorAutoResolveQueryKey,
  updateErrorAutoResolveMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { queryKeyPrefix } from '@/lib/refresh'
import {
  AUTO_RESOLVE_HINT_HOURS,
  NEXT_PASS_NOTE,
  autoResolveHint,
} from './auto-resolve'
import { formatQuietPeriod } from './automation-settings'

const dismissKey = (projectId: number) =>
  `temps:auto-resolve-hint-dismissed:${projectId}`

function wasDismissed(projectId: number): boolean {
  try {
    return window.localStorage.getItem(dismissKey(projectId)) === '1'
  } catch {
    return false
  }
}

/**
 * On the unresolved list of a service without auto-resolve, says how many
 * issues have been quiet for a week once there are enough to matter, and
 * turns auto-resolve on in one click. Dismissed per service.
 */
export function AutoResolveHint({
  projectId,
  projectSlug,
}: {
  projectId: number
  projectSlug: string
}) {
  const queryClient = useQueryClient()
  const [dismissed, setDismissed] = useState(() => wasDismissed(projectId))
  const preview = useQuery({
    ...getErrorAutoResolveOptions({
      path: { project_id: projectId },
      query: { preview_hours: AUTO_RESOLVE_HINT_HOURS },
    }),
    staleTime: 5 * 60_000,
    retry: false,
    enabled: !dismissed,
  })
  const turnOn = useMutation({
    ...updateErrorAutoResolveMutation(),
    meta: { errorTitle: 'Failed to turn on auto-resolve' },
    onSuccess: (next) => {
      toast.success(
        `Issues now resolve after ${formatQuietPeriod(next.after_hours ?? AUTO_RESOLVE_HINT_HOURS)} without events`,
        { description: NEXT_PASS_NOTE }
      )
      void queryClient.invalidateQueries({
        queryKey: queryKeyPrefix(getErrorAutoResolveQueryKey, {
          path: { project_id: projectId },
        }),
      })
    },
  })
  const text = preview.data ? autoResolveHint(preview.data) : null
  if (dismissed || !text) return null
  return (
    <Callout tone="info">
      <p>{text}</p>
      <div className="flex flex-wrap items-center gap-3">
        <Button
          type="button"
          size="sm"
          aria-disabled={turnOn.isPending || undefined}
          onClick={() => {
            if (turnOn.isPending) return
            turnOn.mutate({
              path: { project_id: projectId },
              body: { after_hours: AUTO_RESOLVE_HINT_HOURS },
            })
          }}
        >
          {turnOn.isPending ? 'Turning on…' : 'Turn on auto-resolve'}
        </Button>
        <Link
          className="text-sm underline"
          to={`/projects/${projectSlug}/errors/automation#setting-error-auto-resolve`}
        >
          Change window
        </Link>
        <Button
          type="button"
          size="sm"
          variant="ghost"
          onClick={() => {
            try {
              window.localStorage.setItem(dismissKey(projectId), '1')
            } catch {
              // A private window keeps it dismissed for this visit only.
            }
            setDismissed(true)
          }}
        >
          Dismiss
        </Button>
      </div>
    </Callout>
  )
}
