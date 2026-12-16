// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ErrorGroupActivityResponse } from '@/api/client/types.gen'

const STATUS_WORDS: Record<string, string> = {
  resolved: 'resolved',
  ignored: 'ignored',
  unresolved: 'reopened',
}

function groupList(
  ids: number[] | undefined,
  shortIds: Record<string, string> | undefined
): string {
  const list = (ids ?? []).map((id) => shortIds?.[String(id)] ?? `#${id}`)
  return list.length > 0 ? list.join(', ') : 'another group'
}

function fingerprints(count: number | null | undefined): string {
  if (count === null || count === undefined) return ''
  return ` (${count} fingerprint${count === 1 ? '' : 's'})`
}

/**
 * One line describing a non-comment activity entry, without its actor:
 * "resolved the group in the next release", "merged #12, #13 into this group".
 */
export function describeActivity(entry: ErrorGroupActivityResponse): string {
  const details = entry.details ?? {}
  switch (entry.kind) {
    case 'comment':
      return 'commented'
    case 'status_changed': {
      const word = STATUS_WORDS[details.status ?? ''] ?? 'changed the status of'
      const suffix = details.in_next_release
        ? ' in the next release'
        : details.status === 'resolved' && details.release
          ? ` in release ${details.release}`
          : ''
      const bulk = details.bulk ? ' (bulk action)' : ''
      return `${word} the group${suffix}${bulk}`
    }
    case 'regressed': {
      const was = details.status === 'ignored' ? 'ignored' : 'resolved'
      const release = details.release ? ` in release ${details.release}` : ''
      return `A new event${release} reopened this ${was} group`
    }
    case 'assigned':
      if (details.ownership_rule && details.assignee) {
        return `Ownership rule ${details.ownership_rule} assigned the new group to ${details.assignee_name ?? `user #${details.assignee.id}`}`
      }
      if (!details.assignee) return 'unassigned the group'
      if (details.assignee.type === 'team') {
        return `assigned the group to ${details.assignee_name ?? `team #${details.assignee.id}`} (team)`
      }
      return `assigned the group to ${details.assignee_name ?? `user #${details.assignee.id}`}`
    case 'merged':
      return `merged ${groupList(details.group_ids, details.group_short_ids)} into this group${fingerprints(details.fingerprints)}`
    case 'unmerged':
      return `took the merge with ${groupList(details.group_ids, details.group_short_ids)} apart${fingerprints(details.fingerprints)}`
    case 'split':
      return `split fingerprints between this group and ${groupList(details.group_ids, details.group_short_ids)}${fingerprints(details.fingerprints)}`
    case 'issue_linked':
      return `linked ${details.issue_title ?? details.issue_url ?? 'an issue'}`
    case 'issue_unlinked':
      return `unlinked ${details.issue_title ?? details.issue_url ?? 'an issue'}`
    case 'resolved_by_commit': {
      const commit = details.commit
        ? `Commit ${details.commit.slice(0, 7)}`
        : 'A commit'
      const named = details.short_id ? ` (it names ${details.short_id})` : ''
      return `${commit} resolved this group${named}`
    }
    case 'auto_resolved': {
      const hours = details.inactive_hours
      const window =
        hours === null || hours === undefined
          ? 'a period'
          : `${hours} hour${hours === 1 ? '' : 's'}`
      return `Resolved automatically after ${window} without events`
    }
    case 'alert_fired': {
      const rule =
        details.rule_name ?? (details.rule_id ? `#${details.rule_id}` : '')
      return rule ? `Alert rule ${rule} fired` : 'An alert rule fired'
    }
    default:
      return 'changed the group'
  }
}

/** Who did it: a name, "Someone" for a deleted user, nobody for an event. */
export function activityActor(
  entry: ErrorGroupActivityResponse
): string | null {
  // An event, a commit, an alert rule or the auto-resolve setting did it,
  // not a person.
  if (
    entry.kind === 'regressed' ||
    entry.kind === 'resolved_by_commit' ||
    entry.kind === 'auto_resolved' ||
    entry.kind === 'alert_fired'
  )
    return null
  // An ownership rule, not a person, assigned the group.
  if (entry.kind === 'assigned' && entry.details?.ownership_rule) return null
  return entry.actor_name ?? 'Someone'
}

/** How the delete confirmation names a comment: its author and opening words. */
export function commentPreview(
  body: string | null | undefined,
  actor: string | null | undefined
): string {
  const text = (body ?? '').replace(/\s+/g, ' ').trim()
  const words = text.length > 40 ? `${text.slice(0, 40).trimEnd()}…` : text
  const quoted = words ? `"${words}"` : 'comment'
  return actor ? `${actor}'s ${quoted}` : quoted
}

/** The rule page an `alert_fired` entry links to, when the rule is known. */
export function activityRuleHref(
  entry: ErrorGroupActivityResponse,
  projectSlug: string | undefined
): string | null {
  const ruleId = entry.details?.rule_id
  if (entry.kind !== 'alert_fired' || !ruleId || !projectSlug) return null
  return `/projects/${projectSlug}/errors/alert-rules/${ruleId}`
}
