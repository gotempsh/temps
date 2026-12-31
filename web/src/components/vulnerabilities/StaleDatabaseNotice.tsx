// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Callout } from '@temps-sdk/ds'
import {
  scanFindingsTotal,
  staleDatabaseLine,
  staleDatabaseReason,
  staleDatabaseTitle,
  type ScanSummary,
} from '@/lib/scan-verdict'

interface StaleDatabaseNoticeProps {
  scan: ScanSummary
  /** Show the scanner's reason under the line instead of as its tooltip. */
  showReason?: boolean
}

/**
 * Shown with a completed scan that ran with a database it could not refresh,
 * in place of a clean verdict. Renders nothing for any other scan.
 */
export function StaleDatabaseNotice({
  scan,
  showReason = false,
}: StaleDatabaseNoticeProps) {
  const reason = staleDatabaseReason(scan)
  if (!reason) return null
  return (
    <Callout
      tone="warning"
      title={
        scanFindingsTotal(scan) === 0
          ? 'No vulnerabilities found with an outdated database'
          : staleDatabaseTitle(scan)
      }
    >
      <p title={showReason ? undefined : reason}>{staleDatabaseLine(scan)}</p>
      {showReason && (
        <p className="mt-2 font-mono text-xs [overflow-wrap:anywhere]">
          {reason}
        </p>
      )}
    </Callout>
  )
}
