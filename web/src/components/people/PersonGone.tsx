// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Link } from 'react-router'
import { UserX } from 'lucide-react'
import { PageState } from '@temps-sdk/ds'
import { Button } from '@/components/ui/button'

/** What a person or visitor page shows when the record is gone (404). */
export function PersonGone({ projectSlug }: { projectSlug: string }) {
  return (
    <PageState
      variant="empty"
      icon={UserX}
      title="This person is no longer here"
      description="No visitor carries this ID. If they were deleted on request, the record is in Deletion requests."
      action={
        <Button variant="outline" asChild>
          <Link to={`/projects/${projectSlug}/analytics/people/deletions`}>
            Deletion requests
          </Link>
        </Button>
      }
    />
  )
}
