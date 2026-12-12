// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'

/** What an empty field or an observer URL must look like before saving. */
export const observerUrlSchema = z.object({
  observer_url: z
    .string()
    .trim()
    .refine(
      (value) => value === '' || value.startsWith('https://'),
      'Must start with https://'
    )
    .refine((value) => {
      if (value === '') return true
      try {
        new URL(value)
        return true
      } catch {
        return false
      }
    }, 'Must be a valid URL'),
})

export type ObserverUrlForm = z.infer<typeof observerUrlSchema>

export type PortState = 'reachable' | 'not_reachable' | 'unmeasured'

/** The headline for one port's result. */
export function portHeadline(port: number, state: PortState): string {
  switch (state) {
    case 'reachable':
      return `Port ${port} reachable`
    case 'not_reachable':
      return `Port ${port} not reachable`
    case 'unmeasured':
      return `Port ${port} not measured`
  }
}

/** The body sent to save `observer_url`; an empty field clears it. */
export function observerBody(form: ObserverUrlForm): {
  observer_url: string | null
} {
  const trimmed = form.observer_url.trim()
  return { observer_url: trimmed === '' ? null : trimmed }
}

/**
 * What one measurement says overall. A port the observer could not measure
 * is neither reachable nor unreachable, so a result with one is incomplete
 * unless another port was definitely not reachable.
 */
export type MeasurementVerdict =
  'unmeasured' | 'reachable' | 'not_reachable' | 'incomplete'

export function measurementVerdict(measurement: {
  measured: boolean
  ports: ReadonlyArray<{ state: PortState }>
}): MeasurementVerdict {
  if (!measurement.measured) return 'unmeasured'
  if (measurement.ports.some((port) => port.state === 'not_reachable'))
    return 'not_reachable'
  if (
    measurement.ports.length === 0 ||
    measurement.ports.some((port) => port.state === 'unmeasured')
  )
    return 'incomplete'
  return 'reachable'
}
