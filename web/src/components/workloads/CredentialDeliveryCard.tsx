// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Where an environment's credentials live inside its containers: the
 * container environment, or only files under the secrets directory. When
 * files cannot be used here (a Docker Compose environment), the card stays
 * visible, shows what a credential would look like, and says why.
 */
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { KeyRound, Loader2 } from 'lucide-react'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'

import {
  getEnvironmentCredentialDelivery,
  setEnvironmentCredentialDelivery,
  type CredentialDeliveryStatus,
  type EnvironmentCredentialDelivery,
} from '@/api/client'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardFooter,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { ChoiceList } from '@/components/ui/choice-list'
import { Skeleton } from '@/components/ui/skeleton'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { problemDetail } from '@/lib/api-problem'

import {
  canChangeDelivery,
  credentialDeliveryKey,
  deliveryChoices,
  fileExample,
  savedToast,
} from './credential-delivery'

const schema = z.object({ mode: z.enum(['env', 'file']) })
type Values = z.infer<typeof schema>

export function CredentialDeliveryCard({
  projectId,
  environmentId,
}: {
  projectId: number
  environmentId: number
}) {
  const queryClient = useQueryClient()
  const queryKey = credentialDeliveryKey(projectId, environmentId)
  const path = { project_id: projectId, environment_id: environmentId }
  const status = useQuery({
    queryKey,
    queryFn: async ({ signal }) =>
      (
        await getEnvironmentCredentialDelivery({
          path,
          signal,
          throwOnError: true,
        })
      ).data,
  })
  const save = useMutation({
    mutationFn: async (mode: EnvironmentCredentialDelivery) =>
      (
        await setEnvironmentCredentialDelivery({
          path,
          body: { mode },
          throwOnError: true,
        })
      ).data,
    meta: { errorTitle: 'Could not change credential delivery' },
    onSuccess: (next) => {
      queryClient.setQueryData(queryKey, next)
      queryClient.invalidateQueries({ queryKey })
      const answer = savedToast(next.mode)
      toast.success(answer.title, { description: answer.description })
    },
  })

  return (
    <Card id="setting-credential-delivery" className="scroll-mt-4">
      <CardHeader className="pb-3">
        <CardTitle className="flex items-center gap-2 text-sm font-medium">
          <KeyRound className="h-4 w-4" aria-hidden />
          Credential delivery
        </CardTitle>
      </CardHeader>
      {status.isError && (
        // A failed refresh keeps the loaded body, and any unsaved choice in
        // it, below the error; only a failed first load has nothing else.
        <CardContent className={status.data === undefined ? '' : 'pb-0'}>
          <ErrorAlert
            title={
              status.data === undefined
                ? 'Could not load credential delivery'
                : 'Could not refresh credential delivery'
            }
            description={problemDetail(
              status.error,
              'How this environment delivers its credentials could not be loaded.'
            )}
            retry={() => status.refetch()}
            retrying={status.isFetching}
          />
        </CardContent>
      )}
      {status.data === undefined ? (
        !status.isError && (
          <CardContent className="space-y-2" aria-busy="true">
            <Skeleton className="h-16 w-full" />
            <Skeleton className="h-16 w-full" />
          </CardContent>
        )
      ) : (
        <DeliveryBody
          // A mode saved elsewhere replaces an unsaved choice.
          key={status.data.mode}
          status={status.data}
          saving={save.isPending}
          saveError={
            save.isError
              ? problemDetail(
                  save.error,
                  'The credential delivery was not changed.'
                )
              : null
          }
          onEdit={save.reset}
          onSave={(mode) => save.mutate(mode)}
        />
      )}
    </Card>
  )
}

function DeliveryBody({
  status,
  saving,
  saveError,
  onEdit,
  onSave,
}: {
  status: CredentialDeliveryStatus
  saving: boolean
  /** Why the last save failed, shown beside Save. */
  saveError: string | null
  /** Told when the choice changes, to clear `saveError`. */
  onEdit: () => void
  onSave: (mode: EnvironmentCredentialDelivery) => void
}) {
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    defaultValues: { mode: status.mode },
  })
  // Not `formState.isDirty`: once a save was tried, that waits for the next
  // validation, and Save would lag behind the choice.
  const changed =
    useWatch({ control: form.control, name: 'mode' }) !== status.mode
  return (
    <form onSubmit={form.handleSubmit(({ mode }) => onSave(mode))}>
      <CardContent className="space-y-3">
        <Controller
          control={form.control}
          name="mode"
          render={({ field }) => (
            <ChoiceList
              label="Credential delivery"
              value={field.value}
              onValueChange={(mode) => {
                field.onChange(mode)
                onEdit()
              }}
              choices={deliveryChoices(status.secrets_dir)}
              disabled={saving || !canChangeDelivery(status)}
            />
          )}
        />

        {!status.file_supported && (
          <div
            role="status"
            className="space-y-2 rounded-md border border-dashed p-3 text-sm"
          >
            <p className="font-medium">
              Files only is not available for this environment
            </p>
            <p className="text-muted-foreground [overflow-wrap:anywhere]">
              {status.unsupported_reason}
            </p>
          </div>
        )}

        <div className="space-y-1">
          <p className="text-xs text-muted-foreground">
            With files only, a credential reaches the app as, e.g.
          </p>
          <ul className="space-y-1 font-mono text-xs text-muted-foreground">
            {fileExample(status.secrets_dir).map((line) => (
              <li key={line} className="[overflow-wrap:anywhere]">
                {line}
              </li>
            ))}
          </ul>
        </div>
      </CardContent>
      <CardFooter className="flex items-center justify-between gap-3">
        {saveError ? (
          <p
            role="alert"
            className="min-w-0 text-xs text-destructive [overflow-wrap:anywhere]"
          >
            {saveError}
          </p>
        ) : (
          <p className="text-xs text-muted-foreground">
            {changed ? 'Applies to the next deployment.' : null}
          </p>
        )}
        <Button type="submit" size="sm" disabled={!changed || saving}>
          {saving && <Loader2 className="mr-2 h-4 w-4 animate-spin" />}
          Save
        </Button>
      </CardFooter>
    </form>
  )
}
