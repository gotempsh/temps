// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useForm } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { z } from 'zod'
import { toast } from 'sonner'
import { Bookmark } from 'lucide-react'
import { Callout, Field } from '@temps-sdk/ds'
import {
  createSavedInsightMutation,
  listSavedInsightsQueryKey,
  updateSavedInsightMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  SavedInsightDefinition,
  SavedInsightResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Textarea } from '@/components/ui/textarea'
import { saveInsightError } from './save-insight-error'

const schema = z.object({
  name: z
    .string()
    .trim()
    .min(1, 'Name the insight')
    .max(200, 'At most 200 characters'),
  description: z.string().trim().max(2000, 'At most 2,000 characters'),
})
type Values = z.infer<typeof schema>

/**
 * The name dialog of a saved insight: creates one from a report's
 * definition, or renames an existing one.
 */
export function SaveInsightDialog({
  open,
  onOpenChange,
  projectId,
  definition,
  defaultName,
  existing,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  projectId: number
  /** The report to save; ignored when renaming. */
  definition?: SavedInsightDefinition
  defaultName: string
  /** Rename this one instead of creating. */
  existing?: SavedInsightResponse
}) {
  const queryClient = useQueryClient()
  const [formError, setFormError] = useState<string | null>(null)
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    values: {
      name: existing?.name ?? defaultName,
      description: existing?.description ?? '',
    },
  })
  const done = (message: string) => {
    toast.success(message)
    void queryClient.invalidateQueries({
      queryKey: listSavedInsightsQueryKey({
        path: { project_id: projectId },
      }).slice(0, 1),
    })
    onOpenChange(false)
  }
  const refused = (error: unknown) => {
    const failure = saveInsightError(error)
    if (failure.field === 'name')
      form.setError('name', { message: failure.message })
    else setFormError(failure.message)
  }
  const create = useMutation({
    ...createSavedInsightMutation(),
    onSuccess: (saved) => done(`Saved “${saved.name}”`),
    onError: refused,
  })
  const update = useMutation({
    ...updateSavedInsightMutation(),
    onSuccess: (saved) => done(`Renamed to “${saved.name}”`),
    onError: refused,
  })
  const busy = create.isPending || update.isPending
  const submit = form.handleSubmit((values) => {
    setFormError(null)
    if (existing) {
      // An update reads null as "unchanged"; "" clears the description.
      update.mutate({
        path: { project_id: projectId, saved_insight_id: existing.id },
        body: { name: values.name, description: values.description },
      })
    } else if (definition) {
      create.mutate({
        path: { project_id: projectId },
        body: {
          name: values.name,
          description: values.description || null,
          definition,
        },
      })
    }
  })
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) setFormError(null)
        onOpenChange(next)
      }}
    >
      <DialogContent>
        <form onSubmit={submit} className="space-y-4">
          <DialogHeader>
            <DialogTitle>
              {existing ? 'Rename insight' : 'Save insight'}
            </DialogTitle>
            <DialogDescription>
              {existing
                ? 'The report it opens stays the same.'
                : 'Saved insights open from Analytics → Insights.'}
            </DialogDescription>
          </DialogHeader>
          <Field label="Name" error={form.formState.errors.name?.message}>
            {(props) => <Input {...props} {...form.register('name')} />}
          </Field>
          <Field
            label="Description"
            optional
            error={form.formState.errors.description?.message}
          >
            {(props) => (
              <Textarea rows={3} {...props} {...form.register('description')} />
            )}
          </Field>
          {formError ? <Callout tone="error">{formError}</Callout> : null}
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => onOpenChange(false)}
            >
              Cancel
            </Button>
            <Button type="submit" disabled={busy}>
              {busy ? 'Saving…' : existing ? 'Rename' : 'Save'}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

/** "Save" in a report's header: keeps the report as a saved insight. */
export function SaveInsightButton({
  projectId,
  definition,
  defaultName,
}: {
  projectId: number
  definition: SavedInsightDefinition
  defaultName: string
}) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <Button variant="outline" size="sm" onClick={() => setOpen(true)}>
        <Bookmark className="mr-2 size-4" aria-hidden />
        Save
      </Button>
      <SaveInsightDialog
        open={open}
        onOpenChange={setOpen}
        projectId={projectId}
        definition={definition}
        defaultName={defaultName}
      />
    </>
  )
}
