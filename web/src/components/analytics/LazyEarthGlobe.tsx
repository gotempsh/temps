// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { lazyPage } from '@/lib/lazy-page'
import { Skeleton } from '@/components/ui/skeleton'

/**
 * The 3D globe with its rendering library (three.js, over 700 KB), downloaded
 * by the two pages that show it, when they do. Import this one, never
 * `./EarthGlobe` itself: that would put the library back in every page.
 */
export const LazyEarthGlobe = lazyPage(
  () => import('./EarthGlobe').then((m) => ({ default: m.EarthGlobe })),
  {
    // As tall as the globe that replaces it (`globeSize`), so nothing moves.
    fallback: (
      <div
        role="status"
        aria-label="Loading globe"
        className="flex min-h-[550px] w-full items-center justify-center"
      >
        <Skeleton className="aspect-square w-3/5 max-w-[420px] rounded-full" />
      </div>
    ),
  }
)
