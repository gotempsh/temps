// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getEnvironmentPostgresLoginOptions,
  setEnvironmentPostgresLoginMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { PostgresLoginKind } from '@/api/client'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { SettingsSection } from '@/components/ui/settings-section'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { problemDetail } from '@/lib/api-problem'
import { zodResolver } from '@hookform/resolvers/zod'
import { SaveRow } from '@temps-sdk/ds'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Database } from 'lucide-react'
import { useId } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'
import { PostgresLoginPreview } from '../PostgresLoginPreview'

const loginSchema = z.object({ enabled: z.boolean() })

const REACHES: Record<PostgresLoginKind, string> = {
  administrator: 'The next deployment can open every database on the service.',
  project: 'The next deployment can open the databases of every environment.',
  environment:
    'The next deployment can open only this environment’s databases.',
}

export function EnvironmentPostgresLoginCard({
  projectId,
  environmentId,
}: {
  projectId: number
  environmentId: number
}) {
  const isAdmin = useIsInstanceAdmin()
  const queryClient = useQueryClient()
  const switchId = useId()
  const detailId = useId()
  const path = { project_id: projectId, environment_id: environmentId }
  const options = getEnvironmentPostgresLoginOptions({ path })
  // A deployment starts a handover and ends it some time later.
  const login = useQuery({ ...options, refetchInterval: 30_000 })
  const form = useForm({
    resolver: zodResolver(loginSchema),
    values: { enabled: login.data?.enabled ?? false },
    resetOptions: { keepDirtyValues: true },
  })
  const enabled = useWatch({ control: form.control, name: 'enabled' })
  const dirty = Boolean(form.formState.dirtyFields.enabled)
  const save = useMutation({
    ...setEnvironmentPostgresLoginMutation(),
    onSuccess: async (updated) => {
      // A poll still on its way may have read the setting before the save.
      await queryClient.cancelQueries({ queryKey: options.queryKey })
      queryClient.setQueryData(options.queryKey, updated)
      void queryClient.invalidateQueries({ queryKey: options.queryKey })
      form.reset({ enabled: updated.enabled }, { keepDirtyValues: false })
      toast.success('Login setting saved. Redeploy to apply it.')
    },
  })

  return (
    <SettingsSection
      id="setting-environment-postgres-login"
      title="PostgreSQL login"
      description="Choose what this environment can open on linked PostgreSQL services."
      icon={Database}
    >
      {login.isPending && <Skeleton className="h-16 w-full" />}
      {login.isError && (
        <Alert variant="destructive">
          <AlertDescription className="space-y-2">
            <p>
              {problemDetail(login.error, 'Could not load the login setting.')}
            </p>
            <Button
              size="sm"
              variant="outline"
              onClick={() => void login.refetch()}
            >
              Retry
            </Button>
          </AlertDescription>
        </Alert>
      )}
      {login.data && (
        <form
          className="space-y-4"
          onSubmit={form.handleSubmit((body) => {
            if (isAdmin && dirty && !save.isPending) save.mutate({ path, body })
          })}
        >
          <div className="flex items-start justify-between gap-4">
            <div className="min-w-0 space-y-1">
              <Label htmlFor={switchId}>Use its own login</Label>
              <div
                id={detailId}
                className="space-y-1 text-sm text-muted-foreground"
              >
                <p>{REACHES[login.data.login]}</p>
                {login.data.handing_over_service_ids.length > 0 && (
                  <p>
                    The previous login keeps access until a new deployment has
                    replaced the running containers.
                  </p>
                )}
                {!isAdmin && (
                  <p>An instance administrator can change this setting.</p>
                )}
              </div>
            </div>
            <Switch
              id={switchId}
              aria-describedby={detailId}
              disabled={!isAdmin || save.isPending}
              checked={enabled}
              onCheckedChange={(value) => {
                save.reset()
                form.setValue('enabled', value, { shouldDirty: true })
              }}
            />
          </div>
          <PostgresLoginPreview
            open={isAdmin && enabled}
            projectId={projectId}
            environmentId={environmentId}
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
