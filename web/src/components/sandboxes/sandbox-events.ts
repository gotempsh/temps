// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  GitBranch,
  HardDrive,
  KeyRound,
  Play,
  Plus,
  RotateCw,
  Square,
  Terminal,
  Timer,
  Trash2,
} from 'lucide-react'
import { fmtDateTime } from '@temps-sdk/ds'
import type { SandboxEvent } from '@/api/client/types.gen'

/**
 * Presentation for each timeline event type: icon, human label, and an
 * optional one-line detail derived from the event's structured payload.
 */
export function eventPresentation(e: SandboxEvent): {
  icon: typeof Plus
  label: string
  detail?: string
} {
  const d = (e.detail ?? {}) as Record<string, unknown>
  switch (e.event_type) {
    case 'created':
      return {
        icon: Plus,
        label: 'Created',
        detail: [d.backend, d.image].filter(Boolean).join(' · ') || undefined,
      }
    case 'stopped':
      return { icon: Square, label: 'Stopped' }
    case 'resumed':
      return { icon: Play, label: 'Resumed' }
    case 'restarted':
      return { icon: RotateCw, label: 'Restarted' }
    case 'timeout_extended':
      return {
        icon: Timer,
        label: 'Timeout extended',
        detail:
          typeof d.extra_secs === 'number'
            ? `+${Math.round(d.extra_secs / 60)}m`
            : undefined,
      }
    case 'resized':
      return {
        icon: HardDrive,
        label: 'Disk resized',
        detail:
          d.from_mb && d.to_mb ? `${d.from_mb} → ${d.to_mb} MiB` : undefined,
      }
    case 'preview_password_set':
      return { icon: KeyRound, label: 'Preview password set' }
    case 'preview_password_cleared':
      return { icon: KeyRound, label: 'Preview password cleared' }
    case 'source_seeded':
      return {
        icon: GitBranch,
        label: 'Source seeded',
        detail: typeof d.type === 'string' ? d.type : undefined,
      }
    case 'destroyed':
      return { icon: Trash2, label: 'Destroyed' }
    // The retention pass destroyed a sandbox left stopped past the
    // instance's retention period: distinct from a user's own destroy so the
    // timeline says why it is gone.
    case 'destroyed_by_retention':
      return {
        icon: Trash2,
        label: 'Destroyed by retention',
        detail:
          typeof d.stopped_at === 'string'
            ? `stopped since ${fmtDateTime(d.stopped_at)}`
            : undefined,
      }
    default:
      return { icon: Terminal, label: e.event_type }
  }
}

/**
 * What the page says about a sandbox that is gone, from its timeline: the
 * newest `destroyed` or `destroyed_by_retention` event (events are newest
 * first). `null` when the timeline has neither, so the page falls back to
 * "not found".
 */
export function destroyedState(
  events: SandboxEvent[]
): { title: string; description: string } | null {
  const destroy = events.find(
    (e) =>
      e.event_type === 'destroyed' || e.event_type === 'destroyed_by_retention'
  )
  if (!destroy) return null
  if (destroy.event_type === 'destroyed_by_retention') {
    return {
      title: 'Destroyed by retention',
      description: `Destroyed ${fmtDateTime(destroy.at)} because it stayed stopped longer than the retention period.`,
    }
  }
  return {
    title: 'Sandbox destroyed',
    description: `Destroyed ${fmtDateTime(destroy.at)}.`,
  }
}
