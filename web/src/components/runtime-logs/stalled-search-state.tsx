// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@/components/ui/button'
import { EmptyState } from '@/components/ui/empty-state'
import { formatSearchedBackTo } from '@/lib/log-search-paging'
import { ArrowUp, Loader2, Search } from 'lucide-react'

/**
 * A log search that matched nothing yet only because the server's search
 * budget ran out before the start of the range: a cursor remains. "No logs
 * found" would be wrong, so say how far the search got and let the user
 * continue it.
 */
export function StalledSearchState({
  searchedBackTo,
  loading,
  error,
  onKeepSearching,
}: {
  searchedBackTo: string | null
  loading: boolean
  error: string | undefined
  onKeepSearching: () => void
}) {
  return (
    <EmptyState
      size="compact"
      icon={Search}
      title="No matches yet"
      description={
        <div className="space-y-1 text-sm text-muted-foreground">
          <p>
            {searchedBackTo
              ? `Searched back to ${formatSearchedBackTo(searchedBackTo)} before the search time limit.`
              : 'The search stopped at its time limit before the start of this range.'}
          </p>
          {error && <p className="text-destructive">{error}</p>}
        </div>
      }
      action={
        <Button
          variant="outline"
          size="sm"
          className="gap-1.5"
          disabled={loading}
          onClick={onKeepSearching}
        >
          {loading ? (
            <Loader2 className="h-3 w-3 animate-spin" />
          ) : (
            <ArrowUp className="h-3 w-3" />
          )}
          {error ? 'Retry' : 'Keep searching'}
        </Button>
      }
    />
  )
}
