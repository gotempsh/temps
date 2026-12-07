// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'
import type {
  DsnForwardingResponse,
  ErrorIssueTemplateResponse,
  PerformanceThresholdsResponse,
} from '@/api/client/types.gen'

/** Auto-resolve: off, or on after a number of quiet hours. */
export function autoResolveFormSchema(minHours: number, maxHours: number) {
  return z
    .object({
      enabled: z.boolean(),
      // An emptied field is NaN; it only matters while auto-resolve is on.
      after_hours: z.number().or(z.nan()),
    })
    .superRefine((value, ctx) => {
      if (!value.enabled) return
      const hours = value.after_hours
      if (!Number.isInteger(hours) || hours < minHours || hours > maxHours) {
        ctx.addIssue({
          code: 'custom',
          path: ['after_hours'],
          message: `Enter a whole number of hours from ${minHours} to ${maxHours}.`,
        })
      }
    })
}
export type AutoResolveFormData = z.output<
  ReturnType<typeof autoResolveFormSchema>
>

/** The hours to send: `null` turns auto-resolve off. */
export function autoResolveBody(value: AutoResolveFormData): number | null {
  return value.enabled ? value.after_hours : null
}

/** "12 hours", "1 day", "30 days": how long a quiet period reads. */
export function formatQuietPeriod(hours: number): string {
  if (hours % 24 === 0) {
    const days = hours / 24
    return `${days} ${days === 1 ? 'day' : 'days'}`
  }
  return `${hours} ${hours === 1 ? 'hour' : 'hours'}`
}

/** Labels typed as one comma-separated line, trimmed and de-duplicated. */
export function parseLabels(text: string): string[] {
  const seen = new Set<string>()
  for (const part of text.split(',')) {
    const label = part.trim()
    if (label) seen.add(label)
  }
  return [...seen]
}

/** The template for issues opened in the project's repository. */
export function issueTemplateFormSchema(limits: ErrorIssueTemplateResponse) {
  return z.object({
    title_prefix: z
      .string()
      .trim()
      .max(
        limits.max_title_prefix_chars,
        `A title prefix can be at most ${limits.max_title_prefix_chars} characters.`
      ),
    labels: z.string().superRefine((text, ctx) => {
      const labels = parseLabels(text)
      if (labels.length > limits.max_labels) {
        ctx.addIssue({
          code: 'custom',
          message: `Use at most ${limits.max_labels} labels.`,
        })
      }
      const long = labels.find((l) => l.length > limits.max_label_chars)
      if (long) {
        ctx.addIssue({
          code: 'custom',
          message: `"${long.slice(0, 20)}…" is longer than ${limits.max_label_chars} characters.`,
        })
      }
    }),
    body_footer: z
      .string()
      .max(
        limits.max_body_footer_chars,
        `A footer can be at most ${limits.max_body_footer_chars.toLocaleString('en-US')} characters.`
      ),
  })
}
export type IssueTemplateFormData = z.output<
  ReturnType<typeof issueTemplateFormSchema>
>

export function issueTemplateFormValues(
  template: ErrorIssueTemplateResponse
): IssueTemplateFormData {
  return {
    title_prefix: template.title_prefix ?? '',
    labels: template.labels.join(', '),
    body_footer: template.body_footer ?? '',
  }
}

/** Empty fields clear the setting on the server. */
export function issueTemplateBody(value: IssueTemplateFormData) {
  return {
    title_prefix: value.title_prefix.trim() || null,
    labels: parseLabels(value.labels),
    body_footer: value.body_footer.trim() ? value.body_footer : null,
  }
}

/** When repeated queries in one trace count as an N+1 issue. */
export function thresholdsFormSchema(limits: PerformanceThresholdsResponse) {
  return z.object({
    n_plus_one_min_repeats: z
      .number({ error: 'Enter a number of queries.' })
      .int('Enter a whole number of queries.')
      .min(
        limits.min_repeats,
        `At least ${limits.min_repeats} repeated queries.`
      )
      .max(
        limits.max_repeats,
        `At most ${limits.max_repeats} repeated queries.`
      ),
    n_plus_one_min_total_ms: z
      .number({ error: 'Enter a duration in milliseconds.' })
      .int('Enter whole milliseconds.')
      .min(0, 'A duration cannot be negative.')
      .max(
        limits.max_total_ms,
        `At most ${limits.max_total_ms.toLocaleString('en-US')} ms.`
      ),
  })
}
export type ThresholdsFormData = z.output<
  ReturnType<typeof thresholdsFormSchema>
>

const DSN_SHAPE = /^https?:\/\/[^@/\s]+@[^/\s]+\/(?:.*\/)?\d+\/?$/

/** Another tracker's DSN to keep sending events to; empty stops forwarding. */
export const forwardingFormSchema = z.object({
  forward_dsn: z
    .string()
    .trim()
    .refine(
      (dsn) => dsn === '' || DSN_SHAPE.test(dsn),
      'Paste a DSN like https://<key>@<host>/<project id>.'
    ),
})
export type ForwardingFormData = z.output<typeof forwardingFormSchema>

/** One line saying whether forwarding works, for a DSN's row. */
export function describeForwarding(f: DsnForwardingResponse): {
  tone: 'off' | 'ok' | 'error' | 'pending'
  text: string
} {
  if (!f.enabled) return { tone: 'off', text: 'Not forwarding' }
  const host = f.target_host ?? 'the other tracker'
  const lastError = f.last_error_at ? Date.parse(f.last_error_at) : null
  const lastSuccess = f.last_success_at ? Date.parse(f.last_success_at) : null
  if (f.last_error && lastError !== null && (lastSuccess ?? 0) <= lastError) {
    return { tone: 'error', text: `Failing to reach ${host}: ${f.last_error}` }
  }
  if (lastSuccess !== null) {
    return {
      tone: 'ok',
      text: `Forwarding to ${host}: ${f.forwarded.toLocaleString('en-US')} sent`,
    }
  }
  return { tone: 'pending', text: `Forwarding to ${host}, nothing sent yet` }
}

/** "1,204 forwarded · 3 failed · 0 dropped", always shown while forwarding. */
export function forwardingCounts(
  f: Pick<DsnForwardingResponse, 'forwarded' | 'failed' | 'dropped'>
): string {
  const n = (value: number) => value.toLocaleString('en-US')
  return `${n(f.forwarded)} forwarded · ${n(f.failed)} failed · ${n(f.dropped)} dropped`
}

/** The time part of the last error line, "14:02" today or a date before. */
export function errorTime(at: string, now: Date): string {
  const when = new Date(at)
  const sameDay = when.toDateString() === now.toDateString()
  return sameDay
    ? when.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
    : when.toLocaleString([], {
        month: 'short',
        day: 'numeric',
        hour: '2-digit',
        minute: '2-digit',
      })
}
