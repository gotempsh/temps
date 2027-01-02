// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Locale } from './locales'

type DateInput = Date | string | number

export interface Formatters {
  /** 1,234.5 */
  number: (value: number) => string
  /** 0.123 → 12.3% */
  percent: (value: number) => string
  /** Sep 17, 2026 */
  date: (value: DateInput) => string
  /** Sep 17, 2026, 3:04 PM */
  dateTime: (value: DateInput) => string
  /** 3:04 PM */
  time: (value: DateInput) => string
  /** 3 hours ago, in 2 days */
  relative: (value: DateInput, now?: DateInput) => string
}

const RELATIVE_UNITS: readonly [Intl.RelativeTimeFormatUnit, number][] = [
  ['year', 31_536_000],
  ['month', 2_592_000],
  ['week', 604_800],
  ['day', 86_400],
  ['hour', 3_600],
  ['minute', 60],
  ['second', 1],
]

function build(locale: Locale): Formatters {
  const number = new Intl.NumberFormat(locale)
  const percent = new Intl.NumberFormat(locale, {
    style: 'percent',
    maximumFractionDigits: 1,
  })
  const date = new Intl.DateTimeFormat(locale, { dateStyle: 'medium' })
  const dateTime = new Intl.DateTimeFormat(locale, {
    dateStyle: 'medium',
    timeStyle: 'short',
  })
  const time = new Intl.DateTimeFormat(locale, { timeStyle: 'short' })
  const relative = new Intl.RelativeTimeFormat(locale, { numeric: 'auto' })
  const at = (format: Intl.DateTimeFormat) => (value: DateInput) => {
    const moment = new Date(value)
    return Number.isNaN(moment.getTime()) ? '—' : format.format(moment)
  }
  return {
    number: (value) => (Number.isFinite(value) ? number.format(value) : '—'),
    percent: (value) => (Number.isFinite(value) ? percent.format(value) : '—'),
    date: at(date),
    dateTime: at(dateTime),
    time: at(time),
    relative: (value, now = Date.now()) => {
      const seconds =
        (new Date(value).getTime() - new Date(now).getTime()) / 1000
      if (Number.isNaN(seconds)) return '—'
      const [unit, size] =
        RELATIVE_UNITS.find(([, size]) => Math.abs(seconds) >= size) ??
        RELATIVE_UNITS[RELATIVE_UNITS.length - 1]
      return relative.format(Math.round(seconds / size), unit)
    },
  }
}

const built = new Map<Locale, Formatters>()

/**
 * A language's formatters, made once: building an `Intl` formatter costs far
 * more than using one, and a long table formats thousands of values.
 */
export function formattersFor(locale: Locale): Formatters {
  let formatters = built.get(locale)
  if (!formatters) {
    formatters = build(locale)
    built.set(locale, formatters)
  }
  return formatters
}
