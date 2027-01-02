// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeliveryAttempt } from '@/api/client'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import {
  EmailProviderLogo,
  type EmailProviderType,
} from '@/components/ui/email-provider-logo'
import {
  Status,
  fmtDateTime,
  fmtRelativeTime,
  type StatusTone,
} from '@temps-sdk/ds'

const OUTCOMES: Record<
  DeliveryAttempt['outcome'],
  { tone: StatusTone; label: string }
> = {
  accepted: { tone: 'ok', label: 'Accepted' },
  refused: { tone: 'error', label: 'Refused' },
  unclear: { tone: 'warn', label: 'May have sent it' },
  started: { tone: 'warn', label: 'No answer yet' },
  skipped: { tone: 'idle', label: 'Skipped' },
}

/**
 * What each provider answered. Only shown when it adds to the verdict: one
 * provider that accepted the email is what the page already says.
 */
export function EmailDeliveryAttempts({
  attempts,
}: {
  attempts: DeliveryAttempt[]
}) {
  if (attempts.every((attempt) => attempt.outcome === 'accepted')) return null
  return (
    <Card>
      <CardHeader className="pb-3">
        <CardTitle className="text-base">Delivery attempts</CardTitle>
      </CardHeader>
      <CardContent>
        <ol className="divide-y divide-border text-sm">
          {attempts.map((attempt, index) => (
            <li key={index} className="space-y-1 py-2 first:pt-0 last:pb-0">
              <div className="flex flex-wrap items-center gap-2">
                <EmailProviderLogo
                  provider={attempt.provider_type as EmailProviderType}
                  size={14}
                />
                <span className="min-w-0 flex-1 font-medium [overflow-wrap:anywhere]">
                  {attempt.provider_name}
                </span>
                <span
                  className="text-xs text-muted-foreground"
                  title={fmtDateTime(attempt.at)}
                >
                  {fmtRelativeTime(attempt.at)}
                </span>
                <Status {...OUTCOMES[attempt.outcome]} />
              </div>
              {attempt.error && (
                <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
                  {attempt.error}
                </p>
              )}
            </li>
          ))}
        </ol>
      </CardContent>
    </Card>
  )
}
