// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ContainerSecurityResponse } from '@/api/client'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { useSaveReadOnlyRoot } from '@/hooks/useContainerSecurity'
import { problemDetail } from '@/lib/api-problem'
import { zodResolver } from '@hookform/resolvers/zod'
import { SaveRow } from '@temps-sdk/ds'
import { useEffect, useState } from 'react'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'

const MAX_FOLDERS = 32

/** The folders named in the text, one per line. */
function folderList(text: string): string[] {
  return text
    .split('\n')
    .map((line) => line.trim())
    .filter(Boolean)
}

/** How many folders the server counts: `/tmp` and repeated names are free. */
function countedFolders(folders: string[]): number {
  const named = new Set(folders.map((folder) => folder.replace(/\/$/, '')))
  named.delete('/tmp')
  return named.size
}

/** What can be said before asking the server, which has the full rules. */
const schema = z
  .object({ readOnly: z.boolean(), folders: z.string() })
  .superRefine((values, context) => {
    if (!values.readOnly) return
    const folders = folderList(values.folders)
    const relative = folders.find((folder) => !folder.startsWith('/'))
    const message = relative
      ? `'${relative}' is not a full path. Start it with /, for example /var/cache/nginx.`
      : countedFolders(folders) > MAX_FOLDERS
        ? `Name at most ${MAX_FOLDERS} folders.`
        : null
    if (message)
      context.addIssue({ code: 'custom', path: ['folders'], message })
  })

type FormValues = z.infer<typeof schema>

function toForm(paths: string[] | null | undefined): FormValues {
  return { readOnly: paths != null, folders: (paths ?? []).join('\n') }
}

/** What the form asks for: `null` is a writable root filesystem. */
function writablePaths(values: FormValues): string[] | null {
  return values.readOnly ? folderList(values.folders) : null
}

/** The saved value in words, for someone about to replace it. */
function describe(paths: string[] | null | undefined): string {
  if (paths == null) return 'the root filesystem is writable'
  if (paths.length === 0) return 'read-only, with no other writable folder'
  return `read-only, with ${paths.join(', ')} writable`
}

/**
 * Whether a service's containers can write to their own files, and the
 * folders that stay writable when they cannot.
 */
export function ReadOnlyRootSetting({
  projectId,
  data,
}: {
  projectId: number
  data: ContainerSecurityResponse
}) {
  const { save, reload } = useSaveReadOnlyRoot(projectId)
  const stored = data.read_only_root_paths ?? null
  const {
    control,
    register,
    handleSubmit,
    reset,
    setError,
    formState: { errors, isDirty },
  } = useForm<FormValues>({
    resolver: zodResolver(schema),
    defaultValues: toForm(stored),
  })
  const readOnly = useWatch({ control, name: 'readOnly' })
  const canEdit = data.can_edit_read_only_root

  // What the unsaved change started from. It stays when the setting is read
  // again, so the save cannot undo somebody else's change unseen.
  const [base, setBase] = useState(stored)
  if (!isDirty && base !== stored) setBase(stored)
  useEffect(() => {
    if (!isDirty) reset(toForm(stored))
  }, [stored, isDirty, reset])

  const submit = handleSubmit(async (values) => {
    try {
      const saved = await save.mutateAsync({
        paths: writablePaths(values),
        expected: base,
      })
      reset(toForm(saved.read_only_root_paths))
      toast.success(
        saved.read_only_root_paths == null
          ? 'Containers can write to their files again. Redeploy to apply it.'
          : 'Read-only root filesystem saved. Redeploy to apply it.'
      )
    } catch (error) {
      if ((error as { status?: number })?.status === 409) {
        const latest = await reload()
        if (latest) {
          // Saving again replaces exactly the value this names.
          const theirs = latest.read_only_root_paths ?? null
          setBase(theirs)
          setError('folders', {
            message: `someone else changed it. It is now ${describe(theirs)}. Save again to replace that.`,
          })
          return
        }
      }
      setError('folders', { message: problemDetail(error, 'Try again.') })
    }
  })

  return (
    <form onSubmit={submit} className="rounded-lg border">
      <div className="flex items-start gap-3 p-3">
        <div className="min-w-0 flex-1 space-y-1">
          <Label htmlFor="read-only-root">Read-only root filesystem</Label>
          <p className="text-xs text-muted-foreground">
            A container cannot change its own files, so an intruder cannot leave
            anything behind. Volumes and {data.always_writable.join(', ')} stay
            writable. A deployment that runs in a microVM is refused while this
            is on.
          </p>
        </div>
        <Controller
          control={control}
          name="readOnly"
          render={({ field }) => (
            <Switch
              id="read-only-root"
              checked={field.value}
              disabled={!canEdit || save.isPending}
              onCheckedChange={field.onChange}
            />
          )}
        />
      </div>
      {readOnly && (
        <div className="space-y-2 px-3 pb-3">
          <Label htmlFor="read-only-root-folders">
            Other writable folders, one per line
          </Label>
          <Textarea
            id="read-only-root-folders"
            rows={3}
            className="font-mono text-xs"
            placeholder={'/var/cache/nginx\n/run'}
            disabled={!canEdit || save.isPending}
            aria-invalid={errors.folders ? true : undefined}
            {...register('folders')}
          />
          <p className="text-xs text-muted-foreground">
            Each starts empty, hides what the image has there, and is kept in
            memory until the container stops.
          </p>
        </div>
      )}
      {errors.folders && (
        <p className="px-3 pb-3 text-sm text-destructive" role="alert">
          Could not save: {errors.folders.message}
        </p>
      )}
      {canEdit && (
        <SaveRow
          dirty={isDirty}
          saving={save.isPending}
          className="border-t p-3"
        />
      )}
    </form>
  )
}
