// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ShieldAutoBanSettings } from '@/api/client/types.gen'
import { z } from 'zod'

/**
 * Automatic bans (ADR 066 D9): the length units, limits and ban schedule the
 * settings form shows. The server checks the same limits.
 */

export const BAN_UNITS = [
  { value: 'minutes', one: 'minute', label: 'Minutes', minutes: 1 },
  { value: 'hours', one: 'hour', label: 'Hours', minutes: 60 },
  { value: 'days', one: 'day', label: 'Days', minutes: 1440 },
] as const

export type BanUnit = (typeof BAN_UNITS)[number]['value']

export interface BanLength {
  amount: number
  unit: BanUnit
}

/** The largest unit that says the length in whole numbers. */
export function toBanLength(minutes: number): BanLength {
  const unit =
    [...BAN_UNITS].reverse().find((u) => minutes % u.minutes === 0) ??
    BAN_UNITS[0]
  return { amount: minutes / unit.minutes, unit: unit.value }
}

export function toMinutes({ amount, unit }: BanLength): number {
  return amount * (BAN_UNITS.find((u) => u.value === unit)?.minutes ?? 1)
}

/** "5 minutes", "7 days", or, when no one unit says it, "4 h 30 min". */
export function fmtBanLength(minutes: number): string {
  const parts = [
    [Math.floor(minutes / 1440), 'd'],
    [Math.floor((minutes % 1440) / 60), 'h'],
    [minutes % 60, 'min'],
  ].filter(([amount]) => amount !== 0)
  if (parts.length > 1) return parts.flat().join(' ')
  const { amount, unit } = toBanLength(minutes)
  const one = BAN_UNITS.find((u) => u.value === unit)?.one ?? unit
  return `${amount.toLocaleString()} ${amount === 1 ? one : unit}`
}

/** How many bans the schedule spells out before "…". */
const SCHEDULE_STEPS = 5

/**
 * How long the first, second, … ban lasts, ending where the length stops
 * growing. `capped` is false when it still grows after the last one shown.
 */
export function banSchedule(
  settings: Pick<
    ShieldAutoBanSettings,
    'first_ban_minutes' | 'backoff_multiplier' | 'max_ban_minutes'
  >
): { minutes: number[]; capped: boolean } {
  const { first_ban_minutes, backoff_multiplier, max_ban_minutes } = settings
  const minutes = [Math.min(first_ban_minutes, max_ban_minutes)]
  while (minutes.length < SCHEDULE_STEPS) {
    const last = minutes[minutes.length - 1]
    const next = Math.min(last * backoff_multiplier, max_ban_minutes)
    if (next <= last) return { minutes, capped: true }
    minutes.push(next)
  }
  return {
    minutes,
    capped: minutes[minutes.length - 1] >= max_ban_minutes,
  }
}

const whole = (min: number, max: number) => {
  const message = `Enter a whole number from ${min.toLocaleString()} to ${max.toLocaleString()}.`
  return z
    .number({ error: message })
    .int(message)
    .min(min, message)
    .max(max, message)
}

const length = (min: number, max: number) =>
  z
    .object({
      amount: z
        .number({ error: 'Enter a number.' })
        .int('Enter a whole number.'),
      unit: z.enum(['minutes', 'hours', 'days']),
    })
    .superRefine((value, ctx) => {
      const minutes = toMinutes(value)
      if (minutes < min || minutes > max) {
        ctx.addIssue({
          code: 'custom',
          path: ['amount'],
          message: `Choose from ${fmtBanLength(min)} to ${fmtBanLength(max)}.`,
        })
      }
    })

/** Secret probes within an hour that ban. */
export const probeThresholdSchema = whole(1, 1000)

export const autoBanSchema = z
  .object({
    probe_threshold: probeThresholdSchema,
    first_ban: length(5, 43_200),
    backoff_multiplier: whole(1, 100),
    max_ban: length(5, 129_600),
    forget_after_days: whole(1, 365),
  })
  .superRefine((value, ctx) => {
    if (toMinutes(value.max_ban) < toMinutes(value.first_ban)) {
      ctx.addIssue({
        code: 'custom',
        path: ['max_ban', 'amount'],
        message: 'The longest ban is at least as long as the first.',
      })
    }
  })

export type AutoBanForm = z.infer<typeof autoBanSchema>

export function autoBanToForm(settings: ShieldAutoBanSettings): AutoBanForm {
  return {
    probe_threshold: settings.probe_threshold,
    first_ban: toBanLength(settings.first_ban_minutes),
    backoff_multiplier: settings.backoff_multiplier,
    max_ban: toBanLength(settings.max_ban_minutes),
    forget_after_days: settings.forget_after_days,
  }
}

/** The settings a valid form saves; `enabled` is its own switch. */
export function autoBanFromForm(
  form: AutoBanForm
): Omit<ShieldAutoBanSettings, 'enabled'> {
  return {
    probe_threshold: form.probe_threshold,
    first_ban_minutes: toMinutes(form.first_ban),
    backoff_multiplier: form.backoff_multiplier,
    max_ban_minutes: toMinutes(form.max_ban),
    forget_after_days: form.forget_after_days,
  }
}
