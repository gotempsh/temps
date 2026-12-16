// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, it } from 'bun:test'
import type { ErrorGroupActivityResponse } from '@/api/client/types.gen'
import {
  activityActor,
  activityRuleHref,
  commentPreview,
  describeActivity,
} from './activity-label'

function entry(
  overrides: Partial<ErrorGroupActivityResponse>
): ErrorGroupActivityResponse {
  return {
    id: 1,
    group_id: 7,
    kind: 'status_changed',
    actor_user_id: 3,
    actor_name: 'Ana',
    body: null,
    details: {},
    created_at: '2026-11-19T10:00:00Z',
    edited_at: null,
    ...overrides,
  }
}

describe('describeActivity', () => {
  it('names a resolve in a given release', () => {
    expect(
      describeActivity(
        entry({ details: { status: 'resolved', release: '2.4.0' } })
      )
    ).toBe('resolved the group in release 2.4.0')
  })

  it('says which commit resolved the group, without a person', () => {
    const resolved = entry({
      kind: 'resolved_by_commit',
      actor_user_id: null,
      actor_name: null,
      details: {
        commit: '9f3c2a1b7e6d5c4b3a291807f6e5d4c3b2a19087',
        short_id: 'SHOP-12',
        release: '9f3c2a1b7e6d5c4b3a291807f6e5d4c3b2a19087',
      },
    })
    expect(describeActivity(resolved)).toBe(
      'Commit 9f3c2a1 resolved this group (it names SHOP-12)'
    )
    expect(activityActor(resolved)).toBeNull()
    expect(
      describeActivity(entry({ kind: 'resolved_by_commit', details: {} }))
    ).toBe('A commit resolved this group')
  })

  it('says an inactive group was resolved automatically', () => {
    const auto = entry({
      kind: 'auto_resolved',
      actor_user_id: null,
      details: { inactive_hours: 24 },
    })
    expect(describeActivity(auto)).toBe(
      'Resolved automatically after 24 hours without events'
    )
    expect(activityActor(auto)).toBeNull()
    expect(
      describeActivity(
        entry({ kind: 'auto_resolved', details: { inactive_hours: 1 } })
      )
    ).toBe('Resolved automatically after 1 hour without events')
  })

  it('names a status change, its next-release variant and a bulk action', () => {
    expect(describeActivity(entry({ details: { status: 'resolved' } }))).toBe(
      'resolved the group'
    )
    expect(
      describeActivity(
        entry({
          details: { status: 'resolved', in_next_release: true, bulk: true },
        })
      )
    ).toBe('resolved the group in the next release (bulk action)')
    expect(describeActivity(entry({ details: { status: 'unresolved' } }))).toBe(
      'reopened the group'
    )
  })

  it('describes a regression with its release and no actor', () => {
    const regressed = entry({
      kind: 'regressed',
      actor_user_id: null,
      actor_name: null,
      details: { status: 'resolved', release: '2.4.1' },
    })
    expect(describeActivity(regressed)).toBe(
      'A new event in release 2.4.1 reopened this resolved group'
    )
    expect(activityActor(regressed)).toBeNull()
  })

  it('describes merges and splits with the other groups', () => {
    expect(
      describeActivity(
        entry({
          kind: 'merged',
          details: { group_ids: [12, 13], fingerprints: 3 },
        })
      )
    ).toBe('merged #12, #13 into this group (3 fingerprints)')
    expect(
      describeActivity(
        entry({ kind: 'split', details: { group_ids: [20], fingerprints: 1 } })
      )
    ).toBe('split fingerprints between this group and #20 (1 fingerprint)')
  })

  it('names the other groups by short ID when they still exist', () => {
    expect(
      describeActivity(
        entry({
          kind: 'merged',
          details: {
            group_ids: [12, 13],
            group_short_ids: { '12': 'SHOP-12' },
            fingerprints: 2,
          },
        })
      )
    ).toBe('merged SHOP-12, #13 into this group (2 fingerprints)')
  })

  it('describes unassigning and falls back for a deleted actor', () => {
    expect(describeActivity(entry({ kind: 'assigned', details: {} }))).toBe(
      'unassigned the group'
    )
    expect(
      describeActivity(
        entry({
          kind: 'assigned',
          details: {
            assignee: { type: 'team', id: 4 },
            assignee_name: 'Payments',
          },
        })
      )
    ).toBe('assigned the group to Payments (team)')
    expect(activityActor(entry({ actor_name: null }))).toBe('Someone')
  })

  it('credits an ownership rule, not a person, with assigning a new group', () => {
    const byRule = entry({
      kind: 'assigned',
      actor_user_id: null,
      actor_name: null,
      details: {
        assignee: { type: 'user', id: 7 },
        assignee_name: 'Ana',
        ownership_rule: 'src/billing/',
      },
    })
    expect(describeActivity(byRule)).toBe(
      'Ownership rule src/billing/ assigned the new group to Ana'
    )
    expect(activityActor(byRule)).toBeNull()
  })

  it('names the issue that was linked or unlinked', () => {
    expect(
      describeActivity(
        entry({
          kind: 'issue_linked',
          details: {
            issue_url: 'https://git.example.test/acme/shop/issues/3',
            issue_title: 'Checkout fails',
          },
        })
      )
    ).toBe('linked Checkout fails')
    expect(
      describeActivity(
        entry({
          kind: 'issue_unlinked',
          details: { issue_url: 'https://tracker.example.test/SHOP-1' },
        })
      )
    ).toBe('unlinked https://tracker.example.test/SHOP-1')
  })
})

describe('commentPreview', () => {
  it('names the author and the opening words of the comment', () => {
    expect(commentPreview('Looks like a  retry\nloop', 'Ada')).toBe(
      'Ada\'s "Looks like a retry loop"'
    )
  })

  it('cuts a long comment at 40 characters', () => {
    expect(commentPreview('x'.repeat(60), null)).toBe(`"${'x'.repeat(40)}…"`)
  })

  it('falls back to "comment" when the body is empty', () => {
    expect(commentPreview('  ', 'Ada')).toBe("Ada's comment")
    expect(commentPreview(null, null)).toBe('comment')
  })
})

describe('alert rule fires', () => {
  it('names the rule, links to it, and has no person as actor', () => {
    const fired = entry({
      kind: 'alert_fired',
      actor_name: null,
      details: { rule_id: 4, rule_name: 'Checkout errors' },
    })
    expect(describeActivity(fired)).toBe('Alert rule Checkout errors fired')
    expect(activityActor(fired)).toBeNull()
    expect(activityRuleHref(fired, 'shop')).toBe(
      '/projects/shop/errors/alert-rules/4'
    )
    expect(describeActivity(entry({ kind: 'alert_fired', details: {} }))).toBe(
      'An alert rule fired'
    )
  })
})
