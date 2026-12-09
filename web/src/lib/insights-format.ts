// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** Numbers of the insight reports, worded for the console. */

/** The fraction digits a currency's minor unit has (2 for USD, 0 for JPY). */
function minorDigits(currency: string): number {
  try {
    return (
      new Intl.NumberFormat('en-US', {
        style: 'currency',
        currency,
      }).resolvedOptions().maximumFractionDigits ?? 2
    )
  } catch {
    return 2
  }
}

/** An amount in minor units (cents) of `currency`: `1250, USD` → `$12.50`. */
export function fmtMinorMoney(minor: number, currency: string): string {
  const code = currency.toUpperCase()
  const digits = minorDigits(code)
  const value = minor / 10 ** digits
  try {
    return new Intl.NumberFormat('en-US', {
      style: 'currency',
      currency: code,
      minimumFractionDigits: digits,
      maximumFractionDigits: digits,
    }).format(value)
  } catch {
    return `${value.toFixed(digits)} ${code}`
  }
}

/** A ratio as a percent: `0.0412` → `4.1%`. */
export function fmtRatio(ratio: number | null | undefined, digits = 1): string {
  if (ratio === null || ratio === undefined || !Number.isFinite(ratio))
    return '—'
  return `${(ratio * 100).toFixed(digits)}%`
}

/** A signed change of a ratio, in percentage points: `+1.2 pts`. */
export function fmtPointChange(change: number | null | undefined): string {
  if (change === null || change === undefined || !Number.isFinite(change))
    return '—'
  const points = change * 100
  const sign = points > 0 ? '+' : points < 0 ? '−' : ''
  return `${sign}${Math.abs(points).toFixed(1)} pts`
}

/** A signed relative change: `0.125` → `+12.5%`. */
export function fmtRelativeChange(change: number | null | undefined): string {
  if (change === null || change === undefined || !Number.isFinite(change))
    return '—'
  const percent = change * 100
  const sign = percent > 0 ? '+' : percent < 0 ? '−' : ''
  return `${sign}${Math.abs(percent).toFixed(1)}%`
}

/** A plain signed number: `+3`, `−1,204`. */
export function fmtSigned(
  value: number | null | undefined,
  digits = 0
): string {
  if (value === null || value === undefined || !Number.isFinite(value))
    return '—'
  const sign = value > 0 ? '+' : value < 0 ? '−' : ''
  return `${sign}${Math.abs(value).toLocaleString('en-US', {
    maximumFractionDigits: digits,
  })}`
}

/**
 * A metric value in the unit the API names: `ratio`, `milliseconds`,
 * `visitors_per_hour` or `minor_units_per_hour` (with `currency`).
 */
export function fmtMetricValue(
  value: number | null | undefined,
  unit: string,
  currency?: string | null
): string {
  if (value === null || value === undefined || !Number.isFinite(value))
    return '—'
  switch (unit) {
    case 'ratio':
      return fmtRatio(value)
    case 'milliseconds':
      return `${Math.round(value).toLocaleString('en-US')} ms`
    case 'visitors_per_hour':
      return `${value.toLocaleString('en-US', { maximumFractionDigits: 1 })}/h`
    case 'minor_units_per_hour':
      return `${fmtMinorMoney(value, currency ?? 'USD')}/h`
    default:
      return value.toLocaleString('en-US', { maximumFractionDigits: 2 })
  }
}

/** The change of a metric value in its unit: points for ratios, else relative. */
export function fmtMetricChange(
  absolute: number | null | undefined,
  relative: number | null | undefined,
  unit: string
): string {
  if (unit === 'ratio') return fmtPointChange(absolute)
  return fmtRelativeChange(relative)
}

/** A 95% interval of a change: `−0.4 to +1.2 pts (95%)`. */
export function fmtInterval(
  lower: number,
  upper: number,
  unit: string
): string {
  if (unit === 'ratio') {
    const lo = fmtPointChange(lower).replace(' pts', '')
    return `${lo} to ${fmtPointChange(upper)} (95%)`
  }
  return `${fmtSigned(lower, 1)} to ${fmtSigned(upper, 1)} (95%)`
}

/** An amount in major units (a goal's value) in its currency. */
export function fmtMajorMoney(amount: number, currency: string): string {
  const code = currency.toUpperCase()
  try {
    return new Intl.NumberFormat('en-US', {
      style: 'currency',
      currency: code,
      maximumFractionDigits: 2,
    }).format(amount)
  } catch {
    return `${amount.toFixed(2)} ${code}`
  }
}
