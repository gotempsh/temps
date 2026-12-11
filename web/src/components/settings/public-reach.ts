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
