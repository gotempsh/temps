// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Tags, X } from 'lucide-react'
import { useState } from 'react'
import { Link } from 'react-router'
import { listUploadedImageNamesOptions } from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import {
  UPLOADED_IMAGE_NAMES_ANCHOR,
  countNames,
  nameTotals,
} from '@/lib/uploaded-image-names'

/** localStorage key with the number of removed names already seen. */
export const UPLOADED_IMAGE_NAMES_DISMISSED_KEY =
  'temps-uploaded-image-names-dismissed'

/** A console left open learns this late of names removed since. */
const REFETCH_INTERVAL_MS = 5 * 60_000

function readDismissed(): string | null {
  try {
    return localStorage.getItem(UPLOADED_IMAGE_NAMES_DISMISSED_KEY)
  } catch {
    // Storage can be unavailable (private mode, disabled): show the banner.
    return null
  }
}

/**
 * App-wide notice for administrators once Temps has removed names from
 * uploaded images. Dismissing it lasts until more are removed, for example on
 * a worker that was away. Names that were only kept are on the Server page.
 */
export function UploadedImageNamesBanner() {
  const isAdmin = useIsInstanceAdmin()
  const [dismissed, setDismissed] = useState(readDismissed)
  const { data } = useQuery({
    ...listUploadedImageNamesOptions(),
    enabled: isAdmin,
    staleTime: 60_000,
    // Temps looks at a server a minute after the start, and at one that was
    // away hours later: a console left open has to ask again.
    refetchInterval: REFETCH_INTERVAL_MS,
  })

  const { removed, kept } = nameTotals(data?.servers)
  if (!isAdmin || removed === 0 || dismissed === String(removed)) return null

  const dismiss = () => {
    setDismissed(String(removed))
    try {
      localStorage.setItem(UPLOADED_IMAGE_NAMES_DISMISSED_KEY, String(removed))
    } catch {
      // Best-effort persistence; the banner stays hidden for this session.
    }
  }

  return (
    <div
      role="status"
      className="flex items-center gap-2 border-b bg-muted/50 px-4 py-2 text-sm"
    >
      <Tags className="size-4 shrink-0 text-muted-foreground" />
      <p className="min-w-0 flex-1 [overflow-wrap:anywhere]">
        <span className="font-medium">
          Temps removed {countNames(removed)} from uploaded images
        </span>
        <span className="text-muted-foreground">
          {kept > 0 ? ` and kept ${kept} that may be in use. ` : '. '}
          <Link
            to={`/monitoring/server#${UPLOADED_IMAGE_NAMES_ANCHOR}`}
            className="font-medium text-foreground underline-offset-2 hover:underline"
          >
            Show names
          </Link>
        </span>
      </p>
      <Button
        variant="ghost"
        size="icon"
        className="size-7 shrink-0"
        onClick={dismiss}
        aria-label="Dismiss uploaded image notice"
      >
        <X className="size-4" />
      </Button>
    </div>
  )
}
