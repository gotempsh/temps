// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { fmtNumber } from '@temps-sdk/ds'
import type { PersonDeletionResponse } from '@/api/client/types.gen'

/** Each count a deletion record reports, in the order the record lists them. */
export function deletionCounts(
  record: PersonDeletionResponse
): { label: string; value: string }[] {
  return [
    {
      label: 'Visitors',
      value: `${fmtNumber(record.visitors_deleted)} of ${fmtNumber(record.visitors_requested)}`,
    },
    { label: 'Events', value: fmtNumber(record.events_deleted) },
    { label: 'Session replays', value: fmtNumber(record.replays_deleted) },
    { label: 'Error events', value: fmtNumber(record.error_events_deleted) },
    {
      label: 'Error groups redacted',
      value: fmtNumber(record.error_groups_redacted),
    },
    {
      label: 'Error alerts',
      value: fmtNumber(record.notifications_deleted + record.alarms_deleted),
    },
    { label: 'Request logs', value: fmtNumber(record.request_logs_deleted) },
    { label: 'Request sessions', value: fmtNumber(record.sessions_deleted) },
    {
      label: 'Web-vitals samples',
      value: fmtNumber(record.performance_metrics_deleted),
    },
    { label: 'Emails deleted', value: fmtNumber(record.emails_deleted) },
    { label: 'Emails redacted', value: fmtNumber(record.emails_redacted) },
    {
      label: 'Email addresses kept',
      value: fmtNumber(record.emails_kept),
    },
    {
      label: 'Revenue records anonymised',
      value: fmtNumber(record.revenue_events_anonymized),
    },
    {
      label: 'Billing customers kept',
      value: fmtNumber(record.customer_refs_kept),
    },
    {
      label: 'AI usage rows untagged',
      value: fmtNumber(record.ai_usage_untagged),
    },
  ]
}

/** A deletion still has work to do, so its page polls. */
export function deletionInFlight(
  record: PersonDeletionResponse | undefined
): boolean {
  return record?.status === 'pending' || record?.status === 'running'
}

export function deletionSubject(record: PersonDeletionResponse): string {
  return record.subject_kind === 'user_id' ? 'User ID' : 'Anonymous visitor'
}
