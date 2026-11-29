// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * How long a worker keeps serving public traffic from its last snapshot when
 * it cannot reach the control plane (ADR-080 D7, ADR-119 D4). The API takes
 * 300 s to 30 days, or null for the default (7 days).
 */

const MINUTE = 60
const HOUR = 60 * MINUTE
const DAY = 24 * HOUR

/** `default` stores null; the rest store their number of seconds. */
export type LeaseChoice = 'default' | `${number}`

export interface LeasePreset {
  value: LeaseChoice
  /** Seconds sent to the API: null for the default. */
  secs: number | null
  label: string
  description: string
}

export const LEASE_PRESETS: LeasePreset[] = [
  {
    value: `${5 * MINUTE}`,
    secs: 5 * MINUTE,
    label: '5 minutes',
    description:
      'Stops soon after the control plane goes away: a removed worker stops quickly, but a short outage takes its apps offline.',
  },
  {
    value: `${DAY}`,
    secs: DAY,
    label: '1 day',
    description: 'Rides out an outage of up to a day.',
  },
  {
    value: 'default',
    secs: null,
    label: '7 days (default)',
    description:
      'Rides out a long outage, such as a laptop control plane asleep over a weekend.',
  },
  {
    value: `${30 * DAY}`,
    secs: 30 * DAY,
    label: '30 days',
    description:
      'The longest allowed. Certificates still cannot renew without the control plane.',
  },
]

/** A lease in words: `5 minutes`, `1 day`, `36 hours`. */
export function formatLease(secs: number): string {
  const unit = (n: number, word: string) => `${n} ${word}${n === 1 ? '' : 's'}`
  if (secs % DAY === 0) return unit(secs / DAY, 'day')
  if (secs % HOUR === 0) return unit(secs / HOUR, 'hour')
  if (secs % MINUTE === 0) return unit(secs / MINUTE, 'minute')
  return unit(secs, 'second')
}

/**
 * The choice that shows a stored lease. Seven days stored explicitly is the
 * default's choice: the worker is granted the same either way.
 */
export function leaseChoiceOf(
  leaseSecs: number | null | undefined,
  defaultSecs: number
): LeaseChoice {
  if (leaseSecs == null || leaseSecs === defaultSecs) return 'default'
  return `${leaseSecs}`
}

/** The presets, plus the stored lease when it is none of them. */
export function leaseChoices(
  leaseSecs: number | null | undefined,
  defaultSecs: number
): LeasePreset[] {
  const current = leaseChoiceOf(leaseSecs, defaultSecs)
  if (leaseSecs == null || LEASE_PRESETS.some((p) => p.value === current))
    return LEASE_PRESETS
  return [
    ...LEASE_PRESETS,
    {
      value: current,
      secs: leaseSecs,
      label: formatLease(leaseSecs),
      description: 'Set through the API. Pick a preset to replace it.',
    },
  ]
}

/** What to send for a choice: seconds, or null for the default. */
export function leaseSecsOf(choice: LeaseChoice): number | null {
  return choice === 'default' ? null : Number(choice)
}

/** A node's lease in words, for the read-only summary: `7 days (default)`. */
export function ingressLeaseSummary(settings: {
  lease_secs?: number | null
  effective_lease_secs: number
}): string {
  const length = formatLease(settings.effective_lease_secs)
  return settings.lease_secs == null ? `${length} (default)` : length
}
