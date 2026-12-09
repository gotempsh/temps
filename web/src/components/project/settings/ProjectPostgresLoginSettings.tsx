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
import { SettingsSection } from '@temps-sdk/ds'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Database } from 'lucide-react'
import { useId } from 'react'
import { toast } from 'sonner'

export function ProjectPostgresLoginSettings({
  projectId,
}: {
  projectId: number
}) {
  const isAdmin = useIsInstanceAdmin()
  const queryClient = useQueryClient()
  const switchId = useId()
  const detailId = useId()
  const path = { project_id: projectId }
  const options = getProjectPostgresLoginOptions({ path })
  const setting = useQuery(options)
  const save = useMutation({
    ...setProjectPostgresLoginMutation(),
    onSuccess: (updated, request) => {
      const { queryKey } = getProjectPostgresLoginOptions({
        path: request.path,
      })
      queryClient.setQueryData(queryKey, updated)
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
      {setting.data && (
        <div className="flex items-start justify-between gap-4">
          <div className="min-w-0 space-y-1">
            <Label htmlFor={switchId}>Use a project login</Label>
            <div
              id={detailId}
              className="space-y-1 text-sm text-muted-foreground"
            >
              <p>
                {setting.data.enabled
                  ? 'The next deployment will use a login that can connect only to this project’s databases. Turning it off restores the service administrator login.'
                  : 'The next deployment will use the service administrator login. Turning this on transfers the project’s databases and app tables to a project login.'}
              </p>
              <p>
                Changes apply at the next deployment. Open connections keep
                their current login.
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
            checked={setting.data.enabled}
            onCheckedChange={(enabled) => {
              if (isAdmin && !save.isPending) {
                save.mutate({ path, body: { enabled } })
              }
            }}
          />
        </div>
      )}
    </SettingsSection>
  )
}
