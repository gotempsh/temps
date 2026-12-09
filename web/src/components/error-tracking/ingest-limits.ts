// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import * as z from 'zod'
import type { ErrorIngestSettings } from '@/api/client'
import { formatBytesBinary } from '@/lib/server-monitoring'

const MIB = 1024 * 1024

/** Read once when error tracking starts, so a save waits for a restart. */
export const LIMITS_APPLY_HINT = 'Applies after a restart.'

/**
 * The spool caps as the form edits them: sizes in MiB, the rest as stored.
 * The bounds are the server's (`ErrorIngestSettings::clamped`), so a value
 * the server would refuse is refused here first, next to its field.
 */
export const ingestLimitsSchema = z.object({
  spool_max_mib: z
    .number({ error: 'Enter a size in MiB' })
    .min(1, 'At least 1 MiB'),
  spool_max_inflight_mib: z
    .number({ error: 'Enter a size in MiB' })
    .min(0.0625, 'At least 0.0625 MiB (64 KiB)'),
  spool_min_free_disk_mib: z
    .number({ error: 'Enter a size in MiB' })
    .min(0, 'Cannot be negative'),
  batch_events: z
    .number({ error: 'Enter a whole number' })
    .int('Enter a whole number')
    .min(1, 'At least 1')
    .max(5000, 'At most 5,000'),
  batch_max_age_ms: z
    .number({ error: 'Enter a whole number' })
    .int('Enter a whole number')
    .min(50, 'At least 50 ms')
    .max(60_000, 'At most 60,000 ms'),
  concurrency: z
    .number({ error: 'Enter a whole number' })
    .int('Enter a whole number')
    .min(1, 'At least 1')
    .max(32, 'At most 32'),
  max_attempts: z
    .number({ error: 'Enter a whole number' })
    .int('Enter a whole number')
    .min(1, 'At least 1')
    .max(100, 'At most 100'),
})

export type IngestLimitsForm = z.infer<typeof ingestLimitsSchema>

/** Bytes as MiB, keeping up to four decimals so 64 KiB reads 0.0625. */
function toMib(bytes: number | undefined, fallback: number): number {
  return Math.round(((bytes ?? fallback) / MIB) * 10_000) / 10_000
}

/** The stored caps as form values; a missing field shows the server default. */
export function ingestLimitsFormValues(
  settings: ErrorIngestSettings
): IngestLimitsForm {
  return {
    spool_max_mib: toMib(settings.spool_max_bytes, 256 * MIB),
    spool_max_inflight_mib: toMib(settings.spool_max_inflight_bytes, 32 * MIB),
    spool_min_free_disk_mib: toMib(
      settings.spool_min_free_disk_bytes,
      512 * MIB
    ),
    batch_events: settings.batch_events ?? 200,
    batch_max_age_ms: settings.batch_max_age_ms ?? 500,
    concurrency: settings.concurrency ?? 4,
    max_attempts: settings.max_attempts ?? 5,
  }
}

/** The form's values as the settings block the server stores. */
export function ingestLimitsBody(
  values: IngestLimitsForm
): ErrorIngestSettings {
  return {
    spool_max_bytes: Math.round(values.spool_max_mib * MIB),
    spool_max_inflight_bytes: Math.round(values.spool_max_inflight_mib * MIB),
    spool_min_free_disk_bytes: Math.round(values.spool_min_free_disk_mib * MIB),
    batch_events: values.batch_events,
    batch_max_age_ms: values.batch_max_age_ms,
    concurrency: values.concurrency,
    max_attempts: values.max_attempts,
  }
}

/**
 * Says a restart is pending when the saved backlog size is not the one the
 * running server reports; `null` when they agree or either is unknown.
 */
export function restartPendingLine(
  saved: ErrorIngestSettings,
  runningBacklogBytes: number | undefined
): string | null {
  if (saved.spool_max_bytes == null || runningBacklogBytes == null) return null
  if (saved.spool_max_bytes === runningBacklogBytes) return null
  return `The server is running with a ${formatBytesBinary(runningBacklogBytes)} backlog. Restart it to apply the saved limits.`
}
