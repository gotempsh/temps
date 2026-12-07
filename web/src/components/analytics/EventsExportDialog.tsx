// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import { useForm, useWatch } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { z } from 'zod'
import { Download } from 'lucide-react'
import { Callout, Field, notify } from '@temps-sdk/ds'
import { exportEventsCsv } from '@/api/client/sdk.gen'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { NumberInput } from '@/components/ui/number-input'
import {
  csvDownload,
  exportFailureMessage,
  isExportBusy,
} from '@/lib/csv-export'
import { saveBlobInBrowser } from '@/pages/service-object-download'

export const EVENTS_EXPORT_DEFAULT_ROWS = 100_000
export const EVENTS_EXPORT_MAX_ROWS = 1_000_000

const schema = z.object({
  event: z.string().trim().max(200, 'At most 200 characters'),
  include_crawlers: z.boolean(),
  max_rows: z
    .number({ message: 'Rows must be a number' })
    .int('Rows must be a whole number')
    .min(1, 'At least 1 row')
    .max(EVENTS_EXPORT_MAX_ROWS, 'At most 1,000,000 rows'),
})
type Values = z.infer<typeof schema>

const RANGE = new Intl.DateTimeFormat('en-GB', {
  day: 'numeric',
  month: 'short',
  hour: '2-digit',
  minute: '2-digit',
})

/** The events in the page's range as a CSV file, one row per event. */
export function EventsExportDialog({
  open,
  onOpenChange,
  projectId,
  startDate,
  endDate,
  environmentId,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  projectId: number
  startDate: Date | undefined
  endDate: Date | undefined
  environmentId: number | undefined
}) {
  const [stoppedAt, setStoppedAt] = useState<number | null>(null)
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    defaultValues: {
      event: '',
      include_crawlers: false,
      max_rows: EVENTS_EXPORT_DEFAULT_ROWS,
    },
  })
  const run = useMutation({
    mutationFn: async (values: Values) => {
      const { data, response } = await exportEventsCsv({
        path: { project_id: projectId },
        query: {
          start: startDate?.toISOString(),
          end: endDate?.toISOString(),
          event_name: values.event || undefined,
          environment_id: environmentId,
          include_crawlers: values.include_crawlers,
          max_rows: values.max_rows,
        },
        parseAs: 'blob',
        throwOnError: true,
      })
      const file = csvDownload(data, response, 'events.csv')
      saveBlobInBrowser(file.blob, file.fileName)
      return { file, maxRows: values.max_rows }
    },
    onSuccess: ({ file, maxRows }) => {
      if (file.truncated) {
        // Keep the dialog open: the user may export the rest.
        setStoppedAt(maxRows)
        return
      }
      notify.ok(`Saved ${file.fileName}`)
      onOpenChange(false)
    },
    onError: (error) => {
      // Busy is shown in the dialog, with Retry; the rest in a toast.
      if (!isExportBusy(error))
        notify.fail('Could not export', exportFailureMessage(error))
    },
  })
  const submit = form.handleSubmit((values) => {
    setStoppedAt(null)
    run.mutate(values)
  })
  const errors = form.formState.errors
  const includeCrawlers = useWatch({
    control: form.control,
    name: 'include_crawlers',
  })
  const maxRows = useWatch({ control: form.control, name: 'max_rows' })
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          setStoppedAt(null)
          run.reset()
        }
        onOpenChange(next)
      }}
    >
      <DialogContent>
        <form onSubmit={submit} className="space-y-4">
          <DialogHeader>
            <DialogTitle>Export events</DialogTitle>
            <DialogDescription>
              {startDate && endDate
                ? `${RANGE.format(startDate)} – ${RANGE.format(endDate)}, the range on this page.`
                : 'The range on this page.'}
            </DialogDescription>
          </DialogHeader>
          <Field label="Event" optional error={errors.event?.message}>
            {(props) => (
              <Input
                {...props}
                placeholder="All events"
                {...form.register('event')}
              />
            )}
          </Field>
          <label className="flex items-center gap-2 text-sm">
            <Checkbox
              checked={includeCrawlers}
              onCheckedChange={(checked) =>
                form.setValue('include_crawlers', checked === true)
              }
            />
            Include crawlers
          </label>
          <Field label="Rows" error={errors.max_rows?.message}>
            {(props) => (
              <NumberInput
                {...props}
                min={1}
                max={EVENTS_EXPORT_MAX_ROWS}
                value={maxRows}
                onValueChange={(value) =>
                  form.setValue('max_rows', value ?? Number.NaN)
                }
              />
            )}
          </Field>
          {isExportBusy(run.error) ? (
            <Callout tone="warning">
              <span className="flex flex-wrap items-center gap-2">
                Two exports are already running on this server. Try again in a
                minute.
                <Button type="submit" size="sm" variant="outline">
                  Retry
                </Button>
              </span>
            </Callout>
          ) : null}
          {stoppedAt !== null ? (
            <Callout tone="info">
              Stopped at {stoppedAt.toLocaleString('en-US')} rows. The last row
              of the file says where to resume.
            </Callout>
          ) : null}
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => onOpenChange(false)}
            >
              Close
            </Button>
            <Button type="submit" disabled={run.isPending}>
              <Download className="mr-2 size-4" aria-hidden />
              {run.isPending ? 'Exporting…' : 'Export CSV'}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
