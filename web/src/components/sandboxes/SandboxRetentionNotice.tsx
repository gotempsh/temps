// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Trash2 } from 'lucide-react'
import { Link } from 'react-router'
import { fmtDateTime } from '@temps-sdk/ds'

/** Where the instance's stopped-sandbox retention period is set. */
export const STOPPED_SANDBOX_RETENTION_HREF =
  '/sandboxes/settings#setting-stopped-sandbox-retention'

/**
 * When retention may destroy this stopped sandbox: from that time on, a
 * retention pass deletes it (passes are batched, so it can be later). `destroysAt` comes from
 * the API (`retention_destroys_at`) and is absent for anything retention
 * never destroys (running sandboxes, workspaces, agent-run sandboxes, or
 * retention turned off), in which case nothing renders.
 */
export function SandboxRetentionNotice({
  destroysAt,
  now,
}: {
  destroysAt: string | null | undefined
  now: number
}) {
  if (!destroysAt) return null
  const due = new Date(destroysAt).getTime() <= now
  return (
    <p className="flex flex-wrap items-center gap-x-1.5 gap-y-1 text-xs text-muted-foreground">
      <Trash2 className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
      <span>
        {due
          ? 'Due for deletion unless resumed'
          : `Deleted after ${fmtDateTime(destroysAt)} unless resumed`}
      </span>
      <span aria-hidden="true">·</span>
      <Link
        to={STOPPED_SANDBOX_RETENTION_HREF}
        className="underline underline-offset-2 hover:text-foreground"
      >
        Retention period
      </Link>
    </p>
  )
}
