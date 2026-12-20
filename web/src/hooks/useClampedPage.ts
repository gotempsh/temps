// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect } from 'react'
import { clampPage } from '@/lib/pagination'

/**
 * Move `page` back into range once `total` says it no longer exists, for
 * example after removing the only item on the last page. Until the total is
 * known (`undefined`), the page is left alone.
 */
export function useClampedPage(
  page: number,
  setPage: (page: number) => void,
  total: number | undefined,
  pageSize: number
) {
  useEffect(() => {
    if (total === undefined) return
    const clamped = clampPage(page, Math.ceil(total / pageSize))
    if (clamped !== page) setPage(clamped)
  }, [page, setPage, total, pageSize])
}
