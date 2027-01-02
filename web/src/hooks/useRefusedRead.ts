// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { isRefusedRead } from '@/lib/query-retry'

/**
 * Whether the server has refused the record a query still holds, and no later
 * read has brought it back. An outage after the refusal replaces the query's
 * error, but it does not give the record back.
 */
export function useRefusedRead(query: {
  error: unknown
  dataUpdatedAt: number
}): boolean {
  const [refusedData, setRefusedData] = useState<number>()
  const refusedNow = isRefusedRead(query.error)
  if (refusedNow && refusedData !== query.dataUpdatedAt) {
    setRefusedData(query.dataUpdatedAt)
  }
  return refusedNow || (!!query.error && refusedData === query.dataUpdatedAt)
}
