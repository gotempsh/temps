// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AlertRuleResponse } from '@/api/client'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { recentFiresLabel } from './alert-rule-fires'

/** "3 h ago · 12 in 24 h", or "Never fired". */
export function LastFired({
  rule,
}: {
  rule: Pick<AlertRuleResponse, 'last_fired_at' | 'fires_24h'>
}) {
  if (!rule.last_fired_at) return <>Never fired</>
  const recent = recentFiresLabel(rule.fires_24h)
  return (
    <>
      <TimeAgo date={rule.last_fired_at} />
      {recent && ` · ${recent}`}
    </>
  )
}
