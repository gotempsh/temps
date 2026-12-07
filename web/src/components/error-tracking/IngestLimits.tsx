// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { zodResolver } from '@hookform/resolvers/zod'
import { Callout, Disclosure, Field, SaveRow } from '@temps-sdk/ds'
import { useEffect } from 'react'
import { useForm } from 'react-hook-form'
import { toast } from 'sonner'
import type { ErrorIngestSettings } from '@/api/client'
import { Input } from '@/components/ui/input'
import { useSettingsPage, useUpdateSettings } from '@/hooks/useSettings'
import { formatBytesBinary } from '@/lib/server-monitoring'
import {
  ingestLimitsBody,
  ingestLimitsFormValues,
  ingestLimitsSchema,
  LIMITS_APPLY_HINT,
  restartPendingLine,
  type IngestLimitsForm,
} from './ingest-limits'

const FIELDS: Array<{
  name: keyof IngestLimitsForm
  label: string
  step: string
}> = [
  { name: 'spool_max_mib', label: 'Backlog size (MiB)', step: 'any' },
  {
    name: 'spool_max_inflight_mib',
    label: 'Waiting for disk writes (MiB)',
    step: 'any',
  },
  {
    name: 'spool_min_free_disk_mib',
    label: 'Free disk kept (MiB)',
    step: 'any',
  },
  { name: 'batch_events', label: 'Events per batch', step: '1' },
  { name: 'batch_max_age_ms', label: 'Batch wait (ms)', step: '1' },
  { name: 'concurrency', label: 'Concurrent writes', step: '1' },
  { name: 'max_attempts', label: 'Attempts before dead-letter', step: '1' },
]

/**
 * The error spool's saved caps and a form to change them. The spool reads
 * them when the server starts, so they are labelled as saved, and a backlog
 * size the server is not running with yet says a restart is pending.
 * Renders nothing for a role that cannot read platform settings.
 */
export function IngestLimits({
  runningBacklogBytes,
}: {
  /** The backlog size the running server enforces, from its status. */
  runningBacklogBytes?: number
}) {
  const settings = useSettingsPage()
  const limits = settings.data?.error_ingest
  if (!limits) return null
  const pending = restartPendingLine(limits, runningBacklogBytes)
  return (
    <section aria-labelledby="ingest-limits" className="space-y-3">
      <h2 id="ingest-limits" className="text-base font-semibold">
        Saved limits
      </h2>
      {pending ? (
        <Callout tone="warning">{pending}</Callout>
      ) : (
        <p className="text-sm text-muted-foreground">{LIMITS_APPLY_HINT}</p>
      )}
      <LimitFacts limits={limits} />
      <Disclosure label="Edit limits">
        <IngestLimitsEditor limits={limits} />
      </Disclosure>
    </section>
  )
}

function LimitFacts({ limits }: { limits: ErrorIngestSettings }) {
  const facts: Array<[string, string]> = [
    ['Backlog size', formatBytesBinary(limits.spool_max_bytes ?? 0)],
    [
      'Waiting for disk writes',
      formatBytesBinary(limits.spool_max_inflight_bytes ?? 0),
    ],
    [
      'Free disk kept',
      formatBytesBinary(limits.spool_min_free_disk_bytes ?? 0),
    ],
    ['Events per batch', limits.batch_events?.toLocaleString() ?? '—'],
    [
      'Batch wait',
      limits.batch_max_age_ms != null ? `${limits.batch_max_age_ms} ms` : '—',
    ],
    ['Concurrent writes', limits.concurrency?.toString() ?? '—'],
    ['Attempts before dead-letter', limits.max_attempts?.toString() ?? '—'],
  ]
  return (
    <dl className="grid grid-cols-1 gap-x-6 gap-y-1 text-sm md:grid-cols-2">
      {facts.map(([label, value]) => (
        <div key={label} className="flex justify-between gap-4">
          <dt className="text-muted-foreground">{label}</dt>
          <dd className="tabular-nums">{value}</dd>
        </div>
      ))}
    </dl>
  )
}

/** Edits the caps in place; the spool reads them when error tracking starts. */
export function IngestLimitsEditor({
  limits,
}: {
  limits: ErrorIngestSettings
}) {
  const update = useUpdateSettings()
  const {
    register,
    handleSubmit,
    reset,
    formState: { errors, isDirty },
  } = useForm<IngestLimitsForm>({
    resolver: zodResolver(ingestLimitsSchema),
    defaultValues: ingestLimitsFormValues(limits),
  })

  // A save from elsewhere shows up here unless this form has edits of its own.
  useEffect(() => {
    reset(ingestLimitsFormValues(limits), { keepDirtyValues: true })
  }, [limits, reset])

  const onSubmit = (values: IngestLimitsForm) => {
    update.mutate(
      { error_ingest: ingestLimitsBody(values) },
      {
        onSuccess: () => {
          reset(values)
          toast.success(`Limits saved. ${LIMITS_APPLY_HINT}`)
        },
        // useUpdateSettings toasts a failure with the server's reason.
      }
    )
  }

  return (
    <form
      noValidate
      onSubmit={handleSubmit(onSubmit)}
      className="space-y-4 text-foreground"
    >
      {/* Locked while saving, so an edit made then is not lost to the reset. */}
      <fieldset
        disabled={update.isPending}
        className="grid grid-cols-1 gap-4 md:grid-cols-2"
      >
        {FIELDS.map((field) => (
          <Field
            key={field.name}
            label={field.label}
            error={errors[field.name]?.message}
          >
            {(props) => (
              <Input
                {...props}
                type="number"
                inputMode="decimal"
                step={field.step}
                {...register(field.name, { valueAsNumber: true })}
              />
            )}
          </Field>
        ))}
      </fieldset>
      <SaveRow
        dirty={isDirty}
        saving={update.isPending}
        hint={LIMITS_APPLY_HINT}
      />
    </form>
  )
}
