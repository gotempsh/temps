// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** A person's timeline entries, worded and linked for the console. */

import type {
  PersonSummary,
  TimelineItem,
  TimelineKind,
} from '@/api/client/types.gen'
import { fmtMinorMoney } from '@/lib/insights-format'

export const TIMELINE_KIND_LABEL: Record<TimelineKind, string> = {
  page_view: 'Page view',
  custom_event: 'Event',
  conversion: 'Conversion',
  survey_response: 'Survey',
  flag_evaluation: 'Flag',
  error: 'Error',
  replay: 'Replay',
  email_sent: 'Email sent',
  email_opened: 'Email opened',
  email_clicked: 'Email clicked',
  revenue: 'Payment',
}

function seconds(ms: number | null | undefined): string {
  if (!ms) return ''
  const total = Math.round(ms / 1000)
  const minutes = Math.floor(total / 60)
  return minutes > 0 ? ` (${minutes}m ${total % 60}s)` : ` (${total}s)`
}

/** One line saying what happened. */
export function timelineSummary(item: TimelineItem): string {
  const detail = item.detail
  switch (detail.type) {
    case 'page_view':
      return `Viewed ${detail.title || detail.path}${detail.starts_session ? ' (new session)' : ''}`
    case 'custom_event':
      return `Sent ${detail.event_name}`
    case 'conversion':
      return `Converted on ${detail.goal_name}`
    case 'survey_response':
      return 'Answered a survey'
    case 'flag_evaluation':
      return detail.flag_key
        ? `Saw ${detail.flag_key}${detail.variant ? `: ${detail.variant}` : ''}`
        : 'Evaluated a flag'
    case 'error':
      return detail.message
        ? `${detail.exception_type}: ${detail.message}`
        : detail.exception_type
    case 'replay':
      return `Recorded a session${seconds(detail.duration_ms)}`
    case 'email':
      if (item.kind === 'email_opened') return `Opened “${detail.subject}”`
      if (item.kind === 'email_clicked')
        return `Clicked ${detail.link_url ?? 'a link'} in “${detail.subject}”`
      return `Was sent “${detail.subject}”`
    case 'revenue': {
      const amount =
        detail.amount_minor !== null && detail.amount_minor !== undefined
          ? ` ${fmtMinorMoney(detail.amount_minor, detail.currency ?? 'USD')}`
          : ''
      return `${detail.event_type.replace(/_/g, ' ')}${amount}`
    }
  }
}

/**
 * The console page of an entry, built from its ids (never from `api_path`,
 * which is an API route). `null` when the entry has no page of its own.
 */
export function timelineHref(
  item: TimelineItem,
  projectSlug: string
): string | null {
  const project = `/projects/${projectSlug}`
  const detail = item.detail
  switch (detail.type) {
    case 'error':
      return `${project}/errors/${detail.error_group_id}/event/${detail.error_event_id}`
    case 'replay':
      return item.device
        ? `${project}/analytics/visitors/${item.device.visitor_id}/session-replay/${detail.id}`
        : null
    case 'email':
      return `/email/${detail.email_id}`
    case 'conversion':
      return `${project}/analytics`
    case 'revenue':
      return `${project}/revenue`
    default:
      return null
  }
}

/** Entries grouped by their local day, newest first as they came. */
export function groupByDay(
  items: TimelineItem[]
): { day: string; items: TimelineItem[] }[] {
  const groups: { day: string; items: TimelineItem[] }[] = []
  for (const item of items) {
    const day = new Date(item.at).toLocaleDateString('en-US', {
      weekday: 'short',
      year: 'numeric',
      month: 'short',
      day: 'numeric',
    })
    const last = groups[groups.length - 1]
    if (last && last.day === day) last.items.push(item)
    else groups.push({ day, items: [item] })
  }
  return groups
}

/** The name a person goes by: name, else email, else user id. */
export function personName(person: PersonSummary): string {
  return (
    person.name ||
    person.email ||
    person.user_id ||
    (person.visitor_id ? 'Anonymous visitor' : 'Unknown person')
  )
}

/** The profile route of a person: by user id, else by visitor id. */
export function personHref(person: PersonSummary, projectSlug: string): string {
  const base = `/projects/${projectSlug}/analytics/people/person`
  if (person.user_id)
    return `${base}?user_id=${encodeURIComponent(person.user_id)}`
  return `${base}?visitor_id=${person.visitor_id ?? ''}`
}

/** A cursor the server refused: the timeline changed under the reader. */
export function isInvalidCursor(error: unknown): boolean {
  const problem = (error ?? {}) as { status?: number; detail?: string }
  return problem.status === 400 && /cursor/i.test(problem.detail ?? '')
}

/** The person a profile route names: `?user_id=` or `?visitor_id=`. */
export function personSelector(
  params: URLSearchParams
): { user_id?: string; visitor_id?: number } | null {
  const userId = params.get('user_id')
  if (userId) return { user_id: userId }
  const visitorId = Number(params.get('visitor_id'))
  if (Number.isSafeInteger(visitorId) && visitorId > 0)
    return { visitor_id: visitorId }
  return null
}

/** The record is gone (404), as opposed to unreadable. */
export function isNotFound(error: unknown): boolean {
  return (error as { status?: number } | null)?.status === 404
}
