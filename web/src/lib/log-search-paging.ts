// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What a log viewer should say about the page walk it has done so far.
 *
 * `POST /logs/search` returns newest-first pages under a per-request search
 * budget. A page can stop early because the budget ran out (`partial`, with
 * `scanned_back_to` saying how far back it got) even when it matched nothing,
 * and its `next_cursor` then resumes exactly where it stopped. So:
 *
 * - an empty page is not "the beginning of the logs" while a cursor remains;
 * - the count on screen is a lower bound whenever the latest page was partial;
 * - only a page without `next_cursor` means the window has been fully read.
 */
export interface LogSearchPageState {
  lines: readonly unknown[]
  next_cursor?: string | null
  partial?: boolean
  scanned_back_to?: string | null
}

export interface LogPagingState {
  /** A `next_cursor` exists: older matches may remain in the window. */
  hasMore: boolean
  /** The latest page stopped on the server's search budget. */
  partial: boolean
  /** How far back the latest partial page got, if it said. */
  searchedBackTo: string | null
  /**
   * More remains but the latest page brought no lines. Scrolling cannot pull
   * the next page (nothing new rendered to scroll past), so the viewer must
   * offer an explicit "Keep searching" instead of auto-loading or claiming
   * there are no logs.
   */
  stalled: boolean
}

/** Paging state after `latest`, the most recently fetched (oldest) page. */
export function logPagingState(
  latest: LogSearchPageState | undefined
): LogPagingState {
  if (!latest) {
    return {
      hasMore: false,
      partial: false,
      searchedBackTo: null,
      stalled: false,
    }
  }
  const hasMore = !!latest.next_cursor
  const partial = !!latest.partial
  return {
    hasMore,
    partial,
    searchedBackTo: partial ? (latest.scanned_back_to ?? null) : null,
    stalled: hasMore && latest.lines.length === 0,
  }
}

/** "Nov 30, 14:02:11" for a `scanned_back_to` instant, in local time. */
export function formatSearchedBackTo(iso: string): string {
  const date = new Date(iso)
  if (Number.isNaN(date.getTime())) return iso
  return date.toLocaleString(undefined, {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
  })
}
