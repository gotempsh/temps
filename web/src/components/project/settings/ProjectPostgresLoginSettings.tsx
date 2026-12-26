// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getProjectPostgresLoginOptions,
  setProjectPostgresLoginMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { problemDetail } from '@/lib/api-problem'
import { PostgresLoginPreview } from './PostgresLoginPreview'
import { clearFormDraft, readFormDraft, saveFormDraft } from '@/lib/form-draft'
import { zodResolver } from '@hookform/resolvers/zod'
import { SaveRow, SettingsSection } from '@temps-sdk/ds'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Database } from 'lucide-react'
import { useEffect, useId } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { z } from 'zod'
import { toast } from 'sonner'

const loginSchema = z.object({ enabled: z.boolean() })

export function ProjectPostgresLoginSettings({
  projectId,
}: {
  projectId: number
}) {
  return <ProjectPostgresLoginForm key={projectId} projectId={projectId} />
}

function ProjectPostgresLoginForm({ projectId }: { projectId: number }) {
  const isAdmin = useIsInstanceAdmin()
  const queryClient = useQueryClient()
  const switchId = useId()
  const detailId = useId()
  const draftKey = `projects:${projectId}:postgres-login`
  const path = { project_id: projectId }
  const options = getProjectPostgresLoginOptions({ path })
  const setting = useQuery(options)
  const storedEnabled = setting.data?.enabled
  const form = useForm({
    resolver: zodResolver(loginSchema),
    values: { enabled: storedEnabled ?? false },
    resetOptions: { keepDirtyValues: true },
  })
  const enabled = useWatch({ control: form.control, name: 'enabled' })
  const dirty = Boolean(form.formState.dirtyFields.enabled)
  const { setValue } = form
  useEffect(() => {
    if (!isAdmin || storedEnabled === undefined) return
    const draft = readFormDraft(draftKey)
    if (typeof draft === 'boolean') {
      setValue('enabled', draft, { shouldDirty: true })
    }
  }, [draftKey, isAdmin, setValue, storedEnabled])
  const save = useMutation({
    ...setProjectPostgresLoginMutation(),
    onSuccess: (updated, request) => {
      const { queryKey } = getProjectPostgresLoginOptions({
        path: request.path,
      })
      queryClient.setQueryData(queryKey, updated)
      if (readFormDraft(draftKey) === request.body.enabled) {
        clearFormDraft(draftKey)
      }
      form.reset(updated, { keepDirtyValues: false })
      void queryClient.invalidateQueries({ queryKey })
      toast.success('Login setting saved. Redeploy to apply it.')
    },
    onError: (error) => {
      toast.error('Could not save the PostgreSQL login setting', {
        description: problemDetail(error, 'Try again.'),
      })
    },
  })

  return (
    <SettingsSection
      title="PostgreSQL login"
      description="Choose the credentials that deployments use for linked PostgreSQL databases."
      icon={Database}
    >
      {setting.isPending && <Skeleton className="h-16 w-full" />}
      {setting.isError && (
        <Alert variant="destructive">
          <AlertDescription className="space-y-2">
            <p>
              {problemDetail(
                setting.error,
                'Could not load the login setting.'
              )}
            </p>
            <Button
              size="sm"
              variant="outline"
              onClick={() => void setting.refetch()}
            >
              Retry
            </Button>
          </AlertDescription>
        </Alert>
      )}
      {storedEnabled !== undefined && (
        <form
          className="space-y-4"
          onSubmit={form.handleSubmit((body) => {
            if (isAdmin && dirty && !save.isPending) {
              save.mutate({ path, body })
            }
          })}
        >
          <div className="flex items-start justify-between gap-4">
            <div className="min-w-0 space-y-1">
              <Label htmlFor={switchId}>Use a project login</Label>
              <div
                id={detailId}
                className="space-y-1 text-sm text-muted-foreground"
              >
                <p>
                  {enabled
                    ? 'Use a login that can connect only to this project’s databases. Enabling this setting transfers the project’s databases and app tables to that login.'
                    : 'Use the service administrator login.'}
                </p>
                <p>
                  Changes apply at the next deployment. Open connections keep
                  their current login.
                </p>
                <p>
                  Project logins require PostgreSQL 16 or newer. Older services
                  use the service administrator login.
                </p>
                {!isAdmin && (
                  <p>An instance administrator can change this setting.</p>
                )}
              </div>
            </div>
            <Switch
              id={switchId}
              aria-describedby={detailId}
              aria-busy={save.isPending}
              aria-disabled={!isAdmin || save.isPending}
              className="aria-disabled:cursor-not-allowed aria-disabled:opacity-50"
              checked={enabled}
              onCheckedChange={(enabled) => {
                if (isAdmin && !save.isPending) {
                  save.reset()
                  if (enabled === storedEnabled) {
                    clearFormDraft(draftKey)
                  } else {
                    saveFormDraft(draftKey, enabled)
                  }
                  setValue('enabled', enabled, { shouldDirty: true })
                }
              }}
            />
          </div>
          <PostgresLoginPreview
            open={isAdmin && enabled}
            projectId={projectId}
          />
          <SaveRow
            dirty={dirty}
            saving={save.isPending}
            disabled={!isAdmin}
            hint={
              save.isError ? (
                <span role="alert" className="text-destructive">
                  {problemDetail(
                    save.error,
                    'Could not save the PostgreSQL login setting. Try again.'
                  )}
                </span>
              ) : undefined
            }
          />
        </form>
      )}
    </SettingsSection>
  )
}
