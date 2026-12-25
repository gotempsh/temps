// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentApiAccessResponse } from '@/api/client'
import {
  getDeploymentApiAccessOptions,
  getDeploymentApiAccessQueryKey,
  listDeploymentTokensQueryKey,
  setDeploymentApiAccessMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { Label } from '@/components/ui/label'
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import { Skeleton } from '@/components/ui/skeleton'
import {
  API_ACCESS_MODES,
  API_FEATURES,
  apiAccessForm,
  apiAccessRequest,
  featuresCutOff,
  type ApiAccessForm,
} from '@/lib/deployment-api-access'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { useEffect } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'

const schema = z
  .object({
    mode: z.enum(['none', 'features', 'full']),
    features: z.array(
      z.enum([
        'visitors',
        'analytics',
        'errors',
        'email',
        'ai',
        'flags',
        'kv',
        'blob',
      ])
    ),
  })
  .refine((form) => form.mode !== 'features' || form.features.length > 0, {
    path: ['features'],
    message: 'Choose at least one feature.',
  })

function AccessForm({
  projectId,
  access,
}: {
  projectId: number
  access: DeploymentApiAccessResponse
}) {
  const queryClient = useQueryClient()
  const form = useForm<ApiAccessForm>({
    resolver: zodResolver(schema),
    defaultValues: apiAccessForm(access),
  })
  const { control, reset, setValue, formState } = form
  const mode = useWatch({ control, name: 'mode' })
  const features = useWatch({ control, name: 'features' })

  useEffect(() => {
    // Without `keepDirty` an edited form would no longer count as edited,
    // which hides the warning below and disables the save.
    reset(apiAccessForm(access), { keepDirtyValues: true, keepDirty: true })
  }, [access, reset])

  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const save = useMutation({
    ...setDeploymentApiAccessMutation(),
    onSuccess: (saved) => {
      queryClient.setQueryData(
        getDeploymentApiAccessQueryKey({ path: { project_id: projectId } }),
        saved
      )
      void queryClient.invalidateQueries({
        queryKey: listDeploymentTokensQueryKey({
          path: { project_id: projectId },
        }),
      })
      reset(apiAccessForm(saved))
      toast.success('API access saved')
    },
    onError: (error, variables) => {
      if (handleSensitiveActionError(error, () => save.mutate(variables)))
        return
      const problem = error as { detail?: string; message?: string }
      toast.error(
        problem.detail || problem.message || 'Failed to save API access'
      )
    },
  })

  const cutOff = featuresCutOff({ mode, features }, access.used_features)

  return (
    <>
      <form
        className="space-y-4"
        onSubmit={form.handleSubmit((values) =>
          save.mutate({
            path: { project_id: projectId },
            body: apiAccessRequest(values),
          })
        )}
      >
        {access.mode === 'full' && !formState.isDirty && (
          <p className="text-sm text-amber-700 dark:text-amber-300">
            This project&apos;s apps hold a token with full access. Choose the
            features they use to limit what a leaked token could do.
          </p>
        )}
        <RadioGroup
          aria-label="Access to the Temps API"
          value={mode}
          onValueChange={(value) =>
            setValue('mode', value as ApiAccessForm['mode'], {
              shouldDirty: true,
              shouldValidate: formState.isSubmitted,
            })
          }
          disabled={save.isPending}
          className="gap-3"
        >
          {API_ACCESS_MODES.map((option) => (
            <div key={option.value} className="flex items-start gap-3">
              <RadioGroupItem
                id={`api-access-${option.value}`}
                value={option.value}
                className="mt-0.5"
              />
              <div className="min-w-0 space-y-0.5">
                <Label htmlFor={`api-access-${option.value}`}>
                  {option.label}
                </Label>
                <p className="text-sm text-muted-foreground">
                  {option.description}
                </p>
              </div>
            </div>
          ))}
        </RadioGroup>

        {mode === 'features' && (
          <fieldset
            className="grid gap-3 pl-7 @lg:grid-cols-2"
            disabled={save.isPending}
          >
            <legend className="sr-only">Features</legend>
            {access.available_features.map(({ feature }) => (
              <div key={feature} className="flex items-start gap-2">
                <Checkbox
                  id={`api-feature-${feature}`}
                  checked={features.includes(feature)}
                  onCheckedChange={(checked) =>
                    setValue(
                      'features',
                      checked === true
                        ? [...features, feature]
                        : features.filter((name) => name !== feature),
                      {
                        shouldDirty: true,
                        shouldValidate: formState.isSubmitted,
                      }
                    )
                  }
                />
                <div className="min-w-0">
                  <Label htmlFor={`api-feature-${feature}`}>
                    {API_FEATURES[feature].label}
                    {access.used_features.includes(feature) && (
                      <span className="ml-2 text-xs font-normal text-muted-foreground">
                        In use
                      </span>
                    )}
                  </Label>
                  <p className="text-xs text-muted-foreground">
                    {API_FEATURES[feature].description}
                  </p>
                </div>
              </div>
            ))}
          </fieldset>
        )}
        {formState.errors.features && (
          <p role="alert" className="text-sm text-destructive">
            {formState.errors.features.message}
          </p>
        )}
        {cutOff.length > 0 && (
          <p
            role="status"
            className="text-sm text-amber-700 dark:text-amber-300"
          >
            This project uses{' '}
            {cutOff.map((feature) => API_FEATURES[feature].label).join(', ')},
            {formState.isDirty
              ? ' which would stop working.'
              : ' which its apps have no access to.'}
          </p>
        )}
        <div className="flex flex-wrap items-center gap-3">
          <Button
            type="submit"
            disabled={save.isPending || (access.chosen && !formState.isDirty)}
          >
            {save.isPending && (
              <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            )}
            Save access
          </Button>
          <p className="text-sm text-muted-foreground">
            Applies to running apps at once.
          </p>
        </div>
      </form>
      {verificationDialog}
    </>
  )
}

/** What this project's apps may do with the token deploys give them. */
export function DeploymentApiAccessCard({ projectId }: { projectId: number }) {
  const query = useQuery(
    getDeploymentApiAccessOptions({ path: { project_id: projectId } })
  )
  return (
    <section
      aria-labelledby="deployment-api-access"
      className="@container space-y-4 border-b pb-6"
    >
      <h2 id="deployment-api-access" className="text-base font-medium">
        Access to the Temps API
      </h2>
      {query.isLoading ? (
        <div className="space-y-3">
          <Skeleton className="h-10 w-full" />
          <Skeleton className="h-10 w-full" />
          <Skeleton className="h-10 w-full" />
        </div>
      ) : query.data ? (
        <AccessForm key={projectId} projectId={projectId} access={query.data} />
      ) : (
        <ErrorAlert
          title="Could not load API access"
          description="What this project's apps may do is not known."
          retry={() => void query.refetch()}
        />
      )}
    </section>
  )
}
