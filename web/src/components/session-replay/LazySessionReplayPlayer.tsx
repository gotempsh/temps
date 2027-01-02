// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { lazyPage } from '@/lib/lazy-page'
import { Skeleton } from '@/components/ui/skeleton'

/**
 * The replay player (rrweb, about 300 KB), downloaded when a recording is
 * opened. Import this one, never `./SessionReplayPlayer` itself: that would
 * put the player back in every project page.
 */
export const LazySessionReplayPlayer = lazyPage(
  () =>
    import('./SessionReplayPlayer').then((m) => ({
      default: m.SessionReplayPlayer,
    })),
  {
    fallback: (
      <Skeleton
        role="status"
        aria-label="Loading replay player"
        className="h-[500px] w-full rounded-lg"
      />
    ),
  }
)
