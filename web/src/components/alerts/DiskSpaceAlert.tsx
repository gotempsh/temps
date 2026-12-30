// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@/components/ui/button'
import { useDiskStatus } from '@/hooks/useDiskStatus'
import { HardDrive, X } from 'lucide-react'
import { Link } from 'react-router'
import { useEffect, useState } from 'react'
import { cn } from '@/lib/utils'

interface DiskSpaceAlertProps {
  dismissible?: boolean
}

/** Usage at or above which the warning is critical. */
const CRITICAL_PERCENT = 90

/** localStorage key holding the warning an administrator dismissed here. */
const DISMISSED_KEY = 'temps-disk-space-alert-dismissed'

type Severity = 'warning' | 'critical'

/** What was dismissed: which disk, and how bad it was at the time. */
interface Dismissal {
  mount: string
  severity: Severity
}

function severityOf(usagePercent: number): Severity {
  return usagePercent >= CRITICAL_PERCENT ? 'critical' : 'warning'
}

function readDismissal(): Dismissal | null {
  try {
    const stored = localStorage.getItem(DISMISSED_KEY)
    if (!stored) return null
    const parsed: unknown = JSON.parse(stored)
    if (
      typeof parsed === 'object' &&
      parsed !== null &&
      'mount' in parsed &&
      typeof parsed.mount === 'string' &&
      'severity' in parsed &&
      (parsed.severity === 'warning' || parsed.severity === 'critical')
    ) {
      return { mount: parsed.mount, severity: parsed.severity }
    }
    return null
  } catch {
    // Storage unavailable (private mode, disabled) or holding something
    // else: nothing was dismissed.
    return null
  }
}

function storeDismissal(dismissal: Dismissal | null): void {
  try {
    if (dismissal) {
      localStorage.setItem(DISMISSED_KEY, JSON.stringify(dismissal))
    } else {
      localStorage.removeItem(DISMISSED_KEY)
    }
  } catch {
    // Best effort: the in-memory state still hides it for this session.
  }
}

/**
 * Whether the warning for `mount` at `severity` was already dismissed. A
 * dismissal covers the disk it was made for, at that severity or a lower
 * one: a disk that goes on filling to critical is announced again.
 */
function covers(
  dismissal: Dismissal | null,
  mount: string,
  severity: Severity
): boolean {
  if (!dismissal || dismissal.mount !== mount) return false
  return dismissal.severity === 'critical' || severity === 'warning'
}

/**
 * Dashboard banner that warns when the control-plane server is running low on
 * disk space. Renders only when disk monitoring is enabled and at least one
 * monitored disk meets or exceeds the configured threshold. Critical (>= 90%)
 * usage uses a red treatment; otherwise orange.
 *
 * Dismissing it is remembered in this browser, so it does not return on the
 * next page load or sign-in. It comes back when there is something new to
 * say: the disk reached critical, another disk became the worst one, or the
 * disk recovered and filled up again (whether or not another disk kept
 * alerting meanwhile).
 */
export function DiskSpaceAlert({ dismissible = true }: DiskSpaceAlertProps) {
  const { data } = useDiskStatus()
  const [dismissal, setDismissal] = useState(readDismissal)

  const alerts = data?.alerts ?? []
  // The worst (highest-usage) disk drives the banner copy and severity.
  const worst = alerts.reduce<(typeof alerts)[number] | undefined>(
    (max, a) => (max && max.usage_percent >= a.usage_percent ? max : a),
    undefined
  )

  // The dismissed disk was measured and is no longer over the threshold: the
  // episode the dismissal was for is over, so that disk's next one is
  // announced. Another disk still alerting does not keep it. A check that
  // did not see the disk (its list came back empty, the disk is unmounted)
  // says nothing about it, so the dismissal stays.
  const recovered =
    data?.enabled === true &&
    dismissal !== null &&
    data.disks.some((disk) => disk.mount_point === dismissal.mount) &&
    !alerts.some((alert) => alert.mount_point === dismissal.mount)
  if (recovered) setDismissal(null)
  // The browser keeps what is dismissed now, whichever way it changed.
  useEffect(() => {
    storeDismissal(dismissal)
  }, [dismissal])

  if (!data?.enabled || !worst) {
    return null
  }

  const severity = severityOf(worst.usage_percent)
  if (dismissible && covers(dismissal, worst.mount_point, severity)) {
    return null
  }

  const dismiss = () => {
    setDismissal({ mount: worst.mount_point, severity })
  }

  const isCritical = severity === 'critical'

  const accent = isCritical
    ? {
        border: 'border-red-200 dark:border-red-900/50',
        bg: 'bg-red-50/60 dark:bg-red-950/20',
        icon: 'text-red-700 dark:text-red-400',
        text: 'text-red-800 dark:text-red-200',
        link: 'text-red-700 hover:text-red-900 dark:text-red-300 dark:hover:text-red-100',
        dismiss:
          'text-red-600/70 hover:text-red-800 dark:text-red-400/70 dark:hover:text-red-200',
      }
    : {
        border: 'border-orange-200 dark:border-orange-900/50',
        bg: 'bg-orange-50/60 dark:bg-orange-950/20',
        icon: 'text-orange-700 dark:text-orange-400',
        text: 'text-orange-800 dark:text-orange-200',
        link: 'text-orange-700 hover:text-orange-900 dark:text-orange-300 dark:hover:text-orange-100',
        dismiss:
          'text-orange-600/70 hover:text-orange-800 dark:text-orange-400/70 dark:hover:text-orange-200',
      }

  const headline = isCritical
    ? 'Disk space critically low'
    : 'Disk space running low'

  // Thin, single-line banner. A passive heads-up shouldn't claim a 3-line
  // padded card — it just states the worst disk's usage and links to the
  // settings page for the full detail / threshold adjustment.
  return (
    <div
      className={cn(
        // Full-width top strip above the sidebar + header — no rounding or
        // margins, just a bottom border so it reads as a banner, not a card.
        'flex items-center gap-2 border-b px-4 py-1.5 text-sm',
        accent.border,
        accent.bg,
        accent.text
      )}
    >
      <HardDrive className={cn('h-4 w-4 shrink-0', accent.icon)} />
      <p className="min-w-0 flex-1 truncate">
        <span className="font-medium">{headline}</span>
        {/* Mobile: keep it actionable with the % used, since the full
            mount/free detail below is hidden on small screens. */}
        <span className="sm:hidden">
          {' '}
          — <strong>{worst.usage_percent.toFixed(0)}% full</strong>
        </span>
        <span className="hidden sm:inline">
          {' '}
          — <span className="font-mono">{worst.mount_point}</span> is{' '}
          <strong>{worst.usage_percent.toFixed(1)}% full</strong>,{' '}
          {worst.available_human} free
          {alerts.length > 1 && ` (${alerts.length} disks over threshold)`}
        </span>
      </p>
      <Link
        to="/settings/disk-monitoring"
        className={cn(
          'shrink-0 font-medium underline-offset-2 hover:underline',
          accent.link
        )}
      >
        Disk settings
      </Link>
      {dismissible && (
        <Button
          size="sm"
          variant="ghost"
          onClick={dismiss}
          aria-label="Dismiss disk space warning"
          className={cn('-mr-1 h-6 w-6 shrink-0 p-0', accent.dismiss)}
        >
          <X className="h-3.5 w-3.5" />
        </Button>
      )}
    </div>
  )
}
