// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { FencedMemberStatus, SwitchoverStatus } from '@/api/client'

/**
 * How the cluster panel presents a switchover Temps started (the Promote
 * action) and members it made read-only. The data is the `switchover` and
 * `fenced_members` of the cluster health report.
 */
export interface SwitchoverPresentation {
  tone: 'progress' | 'success' | 'warning' | 'danger'
  title: string
  body: string
}

const PHASE_TITLE: Record<SwitchoverStatus['phase'], string> = {
  preflight: 'Checking the cluster',
  fence: 'Making the primary read-only',
  catch_up: 'Waiting for the standby to catch up',
  promote: 'Promoting the standby',
  waiting_for_promotion: 'Waiting for the promotion',
  completed: 'Switchover completed',
  refused: 'Switchover refused',
  failed: 'Switchover stopped',
  abandoned: 'Switchover undone',
  abandoned_read_only: 'Switchover undone, primary still read-only',
  stalled: 'Switchover not finished',
}

function toneOf(
  phase: SwitchoverStatus['phase']
): SwitchoverPresentation['tone'] {
  switch (phase) {
    case 'preflight':
    case 'fence':
    case 'catch_up':
    case 'promote':
    case 'waiting_for_promotion':
      return 'progress'
    case 'completed':
      return 'success'
    case 'refused':
    case 'abandoned':
      return 'warning'
    case 'failed':
    case 'stalled':
    case 'abandoned_read_only':
      return 'danger'
  }
}

/** Whether the switchover is still running, so the panel polls faster. */
export function switchoverIsActive(status: SwitchoverStatus): boolean {
  return toneOf(status.phase) === 'progress'
}

export function describeSwitchover(
  status: SwitchoverStatus
): SwitchoverPresentation {
  const from = status.previous_primary ? ` from ${status.previous_primary}` : ''
  return {
    tone: toneOf(status.phase),
    title: `${PHASE_TITLE[status.phase]}: ${status.target}${from}`,
    body: status.detail,
  }
}

/**
 * One line per member Temps made read-only because it kept taking writes
 * while the failover monitor was demoting it.
 */
export function describeFencedMembers(members: FencedMemberStatus[]): string[] {
  return members.map((m) => `${m.member} is read-only: ${m.reason}`)
}
