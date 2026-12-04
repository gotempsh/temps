// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getProjectsOptions } from '@/api/client/@tanstack/react-query.gen'
import { getPluginGrants, putPluginGrants } from '@/api/client/sdk.gen'
import type { PluginGrantsResponse } from '@/api/client/types.gen'
import { PluginGrantFields } from '@/components/plugins/PluginGrantFields'
import { PluginReach } from '@/components/plugins/PluginWriteScope'
import { PluginAdminOnly } from '@/components/plugins/PluginAdminOnly'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { useAuth } from '@/contexts/AuthContext'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { useDebounce } from '@/hooks/useDebounce'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { problemDetail } from '@/lib/api-problem'
import { RUNNING_PLUGINS_URL } from '@/lib/add-plugin-navigation'
import {
  grantedApiPermissions,
  MAX_WRITE_SERVICES,
  pluginGrantErrors,
  pluginGrantsBody,
  pluginGrantsSchema,
  type PluginGrantsValues,
} from '@/lib/plugin-grants'
import { canManageExternalPlugins } from '@/lib/plugin-registry'
import { isStepUpRequired } from '@/lib/sensitiveActionProblem'
import { Button } from '@/components/ui/button'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { PageHeader, SaveRow } from '@temps-sdk/ds'
import { useEffect, useState } from 'react'
import { Controller, useForm } from 'react-hook-form'
import { Link, useParams } from 'react-router'
import { toast } from 'sonner'
import { z } from 'zod'

const schema = z.object({ grants: pluginGrantsSchema })

const grantsKey = (name: string) => ['external-plugin-grants', name]

/** What is granted, as the form holds it. */
function formValues(grants: PluginGrantsResponse): PluginGrantsValues {
  return {
    permissions: grants.permissions,
    ai_daily_call_limit: grants.ai.daily_call_limit,
    ai_max_output_tokens: grants.ai.max_output_tokens,
    write_areas: grants.write_areas,
    write_project_ids: grants.write_project_ids ?? null,
    api_permissions: grantedApiPermissions(grants.api_permissions),
    permission_projects: grants.permission_projects.map(
      ({ permission, project_ids }) => ({
        permission,
        project_ids: project_ids ?? null,
      })
    ),
  }
}

/** What one plugin asks for, and what of it is allowed. */
export function PluginPermissionsPage() {
  const { name = '' } = useParams()
  usePageTitle(`Permissions for ${name}`)
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Plugins', href: RUNNING_PLUGINS_URL },
      { label: name },
      { label: 'Permissions' },
    ])
  }, [setBreadcrumbs, name])
  const { user } = useAuth()
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        title={`Permissions for ${name}`}
        description="Changes apply to the plugin's next call, without a restart."
      />
      {canManageExternalPlugins(user?.role) ? (
        <PluginPermissions key={name} name={name} />
      ) : (
        <PluginAdminOnly title="Only an administrator can see what a plugin may do" />
      )}
    </div>
  )
}

function PluginPermissions({ name }: { name: string }) {
  const grants = useQuery({
    queryKey: grantsKey(name),
    queryFn: async () =>
      (await getPluginGrants({ path: { name }, throwOnError: true })).data,
    retry: false,
    staleTime: 0,
    // A read in the background would take back what is being edited.
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  })
  if (grants.isError)
    return (
      <ReadFailure
        resource="the permissions of this plugin"
        error={grants.error}
        onRetry={() => void grants.refetch()}
      />
    )
  // Never edited from what an earlier visit read: another administrator may
  // have changed it since.
  if (grants.isPending || !grants.isFetchedAfterMount)
    return (
      <div
        role="status"
        aria-label="Loading plugin permissions"
        className="space-y-3"
      >
        {[0, 1, 2].map((row) => (
          <Skeleton key={row} className="h-16 w-full" />
        ))}
      </div>
    )
  // A new revision is a new starting point: what was read is what is edited.
  return (
    <PluginPermissionsForm
      key={grants.data.revision}
      name={name}
      grants={grants.data}
      onReload={() => void grants.refetch()}
    />
  )
}

/** Whether a save was refused because the grants changed after they were read. */
function changedSinceRead(error: unknown): boolean {
  return (
    !!error &&
    typeof error === 'object' &&
    (error as { type?: unknown }).type ===
      'https://temps.sh/probs/plugin-grants-changed'
  )
}

function PluginPermissionsForm({
  name,
  grants,
  onReload,
}: {
  name: string
  grants: PluginGrantsResponse
  onReload: () => void
}) {
  const queries = useQueryClient()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  // The services a permission can be limited to. Only so many are listed at
  // once; searching by name reaches the rest.
  const [search, setSearch] = useState('')
  const term = useDebounce(search.trim(), 250)
  const firstServices = useQuery(
    getProjectsOptions({ query: { page: 1, per_page: MAX_WRITE_SERVICES } })
  )
  const foundServices = useQuery({
    ...getProjectsOptions({
      query: { page: 1, per_page: MAX_WRITE_SERVICES, search: term },
    }),
    enabled: term !== '',
  })
  const services = term === '' ? firstServices : foundServices
  const form = useForm<{ grants: PluginGrantsValues }>({
    resolver: zodResolver(schema),
    defaultValues: { grants: formValues(grants) },
  })
  const save = useMutation({
    mutationFn: async (values: PluginGrantsValues) =>
      (
        await putPluginGrants({
          path: { name },
          // Refused if someone changed the grants since they were read,
          // instead of undoing their change.
          body: { ...pluginGrantsBody(values), revision: grants.revision },
          throwOnError: true,
        })
      ).data,
    onSuccess: (saved) => {
      queries.setQueryData(grantsKey(name), saved)
      form.reset({ grants: formValues(saved) })
      toast.success(
        'Plugin permissions updated. New calls use these grants immediately.'
      )
    },
  })
  async function submit(values: PluginGrantsValues) {
    try {
      await save.mutateAsync(values)
    } catch (error) {
      // Any other failure is shown next to the save button.
      handleSensitiveActionError(error, () => void submit(values))
    }
  }
  return (
    <>
      {verificationDialog}
      <form
        onSubmit={form.handleSubmit(({ grants: values }) => submit(values))}
        className="space-y-6"
      >
        <Controller
          control={form.control}
          name="grants"
          render={({ field }) => (
            <PluginGrantFields
              value={field.value}
              onChange={field.onChange}
              disabled={save.isPending}
              requested={grants.requested_permissions}
              apiRequests={grants.api_permissions}
              limitable={grants.limitable_permissions}
              services={(services.data?.projects ?? []).map((service) => ({
                id: service.id,
                name: service.name,
              }))}
              servicesLoading={services.isPending}
              servicesFailed={services.isError}
              servicesTotal={services.data?.total}
              servicesSearch={search}
              onServicesSearch={setSearch}
              serviceNames={Object.fromEntries(
                (firstServices.data?.projects ?? []).map((service) => [
                  service.id,
                  service.name,
                ])
              )}
            />
          )}
        />
        <PluginReach reach={grants} />
        {!grants.ai.configured && (
          <p className="text-sm text-muted-foreground">
            {grants.ai.reason || 'No AI provider is configured.'}{' '}
            <Link className="underline" to={grants.ai.setup_path}>
              Configure AI
            </Link>
          </p>
        )}
        <p className="text-xs break-all text-muted-foreground">
          Audit actor: {grants.actor.id}
        </p>
        {pluginGrantErrors(form.formState.errors.grants).map((message) => (
          <p key={message} role="alert" className="text-sm text-destructive">
            {message}
          </p>
        ))}
        {save.isError && !isStepUpRequired(save.error) && (
          <div
            role="alert"
            className="flex flex-wrap items-center gap-3 text-sm text-destructive"
          >
            <span>
              {problemDetail(
                save.error,
                'The permissions were not saved. Try again.'
              )}
            </span>
            {changedSinceRead(save.error) && (
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={onReload}
              >
                Load the current permissions
              </Button>
            )}
          </div>
        )}
        <SaveRow
          sticky
          dirty={form.formState.isDirty}
          saving={save.isPending}
          label="Save permissions"
        />
      </form>
    </>
  )
}
