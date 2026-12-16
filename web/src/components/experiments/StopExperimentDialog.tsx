// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation } from '@tanstack/react-query'
import { Controller, useForm } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { z } from 'zod'
import { Field, notify } from '@temps-sdk/ds'
import { stopExperimentMutation } from '@/api/client/@tanstack/react-query.gen'
import type { ExperimentResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { useInvalidateExperiment } from './use-invalidate-experiment'

const schema = z.object({
  reason: z
    .string()
    .trim()
    .min(1, 'Say why it stops')
    .max(500, 'At most 500 characters'),
  serveControl: z.boolean(),
})
type Values = z.infer<typeof schema>

/**
 * Stop a running experiment, with a reason, optionally serving control
 * everywhere. Also retries a stop that did not finish: the server resumes
 * what that stop recorded, so the retry shows its reason and choice locked.
 */
export function StopExperimentDialog({
  open,
  onOpenChange,
  experiment,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  experiment: ExperimentResponse
}) {
  const invalidate = useInvalidateExperiment(experiment.project_id)
  const retrying = experiment.status === 'stopping'
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    values: {
      reason: experiment.stop_reason ?? '',
      serveControl: retrying ? experiment.stop_serve_control : true,
    },
  })
  const stop = useMutation({
    ...stopExperimentMutation(),
    meta: { errorTitle: 'Could not stop the experiment' },
    onSuccess: () => {
      notify.ok(`Stopped ${experiment.name}`)
      invalidate()
      onOpenChange(false)
    },
  })
  const submit = form.handleSubmit((values) =>
    stop.mutate({
      path: { project_id: experiment.project_id, experiment_id: experiment.id },
      body: { reason: values.reason, serve_control: values.serveControl },
    })
  )
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <form onSubmit={submit} className="space-y-4">
          <DialogHeader>
            <DialogTitle>
              {retrying ? 'Finish stopping' : 'Stop'} {experiment.name}?
            </DialogTitle>
            <DialogDescription>
              {retrying
                ? 'The stop resumes as it was started.'
                : 'Exposure recording returns to what it was before the experiment. A stopped experiment cannot be restarted, but it can run again as a new draft.'}
            </DialogDescription>
          </DialogHeader>
          <Field label="Reason" error={form.formState.errors.reason?.message}>
            {(props) => (
              <Textarea
                rows={3}
                placeholder="new-layout wins on Signup"
                readOnly={retrying && !!experiment.stop_reason}
                {...props}
                {...form.register('reason')}
              />
            )}
          </Field>
          <Controller
            control={form.control}
            name="serveControl"
            render={({ field }) => (
              <Field
                label="Serve control everywhere"
                description="Replaces the flag's rules in every environment with the control value. The rules are kept on the experiment."
              >
                {(props) => (
                  <Switch
                    {...props}
                    disabled={retrying}
                    checked={field.value}
                    onCheckedChange={field.onChange}
                  />
                )}
              </Field>
            )}
          />
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => onOpenChange(false)}
            >
              Cancel
            </Button>
            <Button
              type="submit"
              variant="destructive"
              disabled={stop.isPending}
            >
              {stop.isPending
                ? 'Stopping…'
                : retrying
                  ? 'Retry stop'
                  : 'Stop experiment'}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
