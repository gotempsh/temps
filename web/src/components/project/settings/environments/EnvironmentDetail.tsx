// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { EnvironmentResponse, ProjectResponse } from '@/api/client'
import {
  deleteEnvironmentMutation,
  getEnvironmentOptions,
  getEnvironmentQueryKey,
  getEnvironmentReachabilityQueryKey,
  getEnvironmentsQueryKey,
  updateEnvironmentSubdomainMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader } from '@/components/ui/card'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ReachNow } from '@/components/reachability/ReachNow'
import { SettingsSection } from '@/components/ui/settings-section'
import { Skeleton } from '@/components/ui/skeleton'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { useSettings } from '@/hooks/useSettings'
import { queryKeyPrefix } from '@/lib/refresh'
import { supersedes } from '@/lib/server-draft'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Globe, Loader2, Trash2 } from 'lucide-react'
import { useState } from 'react'
import { Link, useParams } from 'react-router'
import { toast } from 'sonner'
import { EnvironmentConfigurationCard } from './EnvironmentConfigurationCard'
import { EnvironmentContainerExecCard } from './EnvironmentContainerExecCard'
import { EnvironmentEgressCard } from './EnvironmentEgressCard'
import { EnvironmentImageSourceCard } from './EnvironmentImageSourceCard'
import { EnvironmentIngressCard } from './EnvironmentIngressCard'
import { EnvironmentPostgresLoginCard } from './EnvironmentPostgresLoginCard'
import { EnvironmentPublicPortsCard } from './EnvironmentPublicPortsCard'
import { EnvironmentVolumesCard } from './EnvironmentVolumesCard'
import { PurgeAssetCacheCard } from './PurgeAssetCacheCard'
import { InternalAccessCard } from '../InternalAccessCard'
import { CredentialDeliveryCard } from '@/components/workloads/CredentialDeliveryCard'
import { environmentEgress } from '@/components/workloads/egress-recording'
import { OutboundActivityCard } from '@/components/workloads/OutboundActivityCard'
import { OutboundRecordingCard } from '@/components/workloads/OutboundRecordingCard'
import { ProjectIpAccessCard } from '../ProjectIpAccessCard'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'

interface EnvironmentDetailProps {
  project: ProjectResponse
  environmentId?: number // Optional: if not provided, will use useParams
  initialEnvironment?: EnvironmentResponse // Optional: initial environment data to use as default
  onDelete?: () => void // Optional: callback after successful deletion
}

function EnvironmentDetailSkeleton() {
  return (
    <div className="space-y-6">
      <div className="flex items-center gap-4">
        <Skeleton className="h-9 w-32" />
      </div>

      <Card>
        <CardHeader>
          <Skeleton className="h-8 w-48" />
          <Skeleton className="h-5 w-96" />
        </CardHeader>
        <CardContent>
          <div className="space-y-6">
            <div>
              <Skeleton className="h-5 w-24 mb-4" />
              <div className="space-y-2">
                {[1, 2].map((i) => (
                  <Skeleton key={i} className="h-10 w-full" />
                ))}
              </div>
            </div>

            <div>
              <Skeleton className="h-5 w-40 mb-4" />
              <div className="space-y-2">
                {[1, 2, 3].map((i) => (
                  <Skeleton key={i} className="h-10 w-full" />
                ))}
              </div>
            </div>
          </div>
        </CardContent>
      </Card>
    </div>
  )
}

const SUBDOMAIN_PATTERN = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/

function SubdomainCard({
  project,
  environment,
  onUpdate,
}: {
  project: ProjectResponse
  environment: EnvironmentResponse
  onUpdate: () => void
}) {
  const { data: settings } = useSettings()
  const previewDomain = (settings?.preview_domain ?? '').replace(/^\*\./, '')

  // The stored host label (e.g. "myproject-production"). Prefer the dedicated
  // `subdomain` field; if the API hasn't been updated yet, fall back to
  // extracting it from `main_url` by stripping the protocol and preview suffix.
  const currentLabel =
    (environment as EnvironmentResponse & { subdomain?: string }).subdomain ??
    environment.main_url
      .replace(/^https?:\/\//, '')
      .replace(new RegExp(`\\.${previewDomain.replace(/\./g, '\\.')}$`), '')

  const [value, setValue] = useState(currentLabel)

  const trimmed = value.trim().toLowerCase()
  const isUnchanged = trimmed === currentLabel
  const isValid = SUBDOMAIN_PATTERN.test(trimmed) && trimmed.length <= 63

  const mutation = useMutation({
    ...updateEnvironmentSubdomainMutation(),
    meta: { errorTitle: 'Failed to rename subdomain' },
    onSuccess: () => {
      toast.success(
        'Subdomain updated. The previous hostname will stop resolving shortly.'
      )
      onUpdate()
    },
  })

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault()
    if (!isValid || isUnchanged) return
    mutation.mutate({
      path: {
        project_id: project.id,
        env_id: environment.id,
      },
      body: { subdomain: trimmed },
    })
  }

  return (
    <SettingsSection
      id="setting-environment-subdomain"
      title="Subdomain"
      icon={Globe}
      description="Rename the auto-managed hostname for this environment. The previous subdomain stops resolving as soon as the change is applied. Custom domains attached to this environment are unaffected."
    >
      <form onSubmit={handleSubmit} className="space-y-4">
        <ReachNow projectId={project.id} environmentId={environment.id} />
        <div>
          <Label htmlFor="subdomain-input">Subdomain</Label>
          <div className="mt-2 flex flex-col gap-2 sm:flex-row sm:items-stretch">
            <div className="flex flex-1 items-stretch overflow-hidden rounded-md border border-input bg-background focus-within:ring-2 focus-within:ring-ring">
              <Input
                id="subdomain-input"
                value={value}
                onChange={(e) => setValue(e.target.value)}
                placeholder="e.g., myapp"
                className="rounded-none border-0 focus-visible:ring-0 focus-visible:ring-offset-0"
                maxLength={63}
                autoComplete="off"
                spellCheck={false}
              />
              {previewDomain && (
                <span className="flex items-center whitespace-nowrap border-l bg-muted/40 px-3 text-sm text-muted-foreground">
                  .{previewDomain}
                </span>
              )}
            </div>
            <Button
              type="submit"
              disabled={!isValid || isUnchanged || mutation.isPending}
              className="sm:w-auto"
            >
              {mutation.isPending && (
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              )}
              Save
            </Button>
          </div>
          {!isValid && trimmed.length > 0 && (
            <p className="mt-2 text-xs text-destructive">
              Use 1–63 lowercase letters, digits, or hyphens. Cannot start or
              end with a hyphen.
            </p>
          )}
          {isValid && (
            <p className="mt-2 text-xs text-muted-foreground">
              DNS-safe slug: lowercase letters, digits, and hyphens (max 63
              chars). Casing is normalized server-side.
            </p>
          )}
        </div>
      </form>
    </SettingsSection>
  )
}

export function EnvironmentDetail({
  project,
  environmentId: propEnvironmentId,
  initialEnvironment,
  onDelete,
}: EnvironmentDetailProps) {
  const { environmentId: paramEnvironmentId } = useParams<{
    environmentId: string
  }>()
  const [showDeleteConfirm, setShowDeleteConfirm] = useState(false)
  const queryClient = useQueryClient()
  const isInstanceAdmin = useIsInstanceAdmin()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()

  // Use prop if provided, otherwise use URL param
  const environmentId = propEnvironmentId ?? Number(paramEnvironmentId)
  const environmentPath = {
    project_id: project.id,
    env_id: Number(environmentId),
  }

  // Use the passed initialEnvironment if available, otherwise fetch
  const {
    data: environment = initialEnvironment,
    isLoading: isLoadingEnvironment,
    error: environmentError,
  } = useQuery({
    ...getEnvironmentOptions({ path: environmentPath }),
    initialData: initialEnvironment,
    staleTime: Infinity, // Keep initial data fresh indefinitely
    gcTime: 1000 * 60 * 10, // 10 minutes - keep in cache
    enabled: !initialEnvironment, // Only fetch if we don't have initial data
  })

  const removeEnvironmentMutation = useMutation({
    ...deleteEnvironmentMutation(),
    onSuccess: () => {
      toast.success('Environment deleted successfully')
      setShowDeleteConfirm(false)
      queryClient.invalidateQueries({ queryKey: ['environments'] })

      // Call the onDelete callback if provided, otherwise fallback to history.back()
      if (onDelete) {
        onDelete()
      } else {
        window.history.back()
      }
    },
    onError: (error, variables) => {
      if (
        handleSensitiveActionError(error, () =>
          removeEnvironmentMutation.mutate(variables)
        )
      ) {
        setShowDeleteConfirm(false)
        return
      }
      const problem = error as { detail?: string; message?: string }
      toast.error(
        problem.detail || problem.message || 'Failed to delete environment'
      )
    },
  })

  if (isLoadingEnvironment) {
    return <EnvironmentDetailSkeleton />
  }

  // Only when there is nothing to show: a refresh that fails after a save
  // must not unmount the settings and lose what is being edited.
  if (environmentError && !environment) {
    return (
      <ErrorAlert
        title="Error loading environment"
        description={environmentError.message}
      />
    )
  }

  // The query above never refetches (it starts from the caller's
  // environment), so a card that saves stores what the server answered under
  // its own key: the page, and a card mounted again later, then show the
  // saved value instead of the one from before. Two cards save the same
  // record and their answers can arrive in either order: the newest copy
  // wins, for every field, and one older than the cached copy is not stored.
  // A read of the environment still on its way may predate the save, so it
  // is cancelled first, and a new one is asked for once the copy is stored.
  const storeSavedEnvironment = async (updated: EnvironmentResponse) => {
    const detailKey = getEnvironmentQueryKey({ path: environmentPath })
    await queryClient.cancelQueries({ queryKey: detailKey })
    queryClient.setQueryData<EnvironmentResponse>(detailKey, (cached) =>
      !cached || supersedes(updated, cached) ? updated : cached
    )
    queryClient.invalidateQueries({ queryKey: detailKey })
    queryClient.invalidateQueries({
      queryKey: queryKeyPrefix(getEnvironmentsQueryKey, {
        path: { project_id: project.id },
      }),
    })
  }

  if (!environment) return null

  // Check if this is a production environment
  const isProduction = environment.slug === 'production'

  return (
    <div className="space-y-6">
      {verificationDialog}
      <EnvironmentConfigurationCard
        project={project}
        environment={environment}
        onUpdate={storeSavedEnvironment}
      />

      {/* A preview cannot follow an image, so the card is not even asked
          for; the server decides the rest. A project hosted elsewhere is
          asked: it may still hold the source it had before it moved, and the
          card is where that is said and removed. */}
      {!environment.is_preview && (
        <EnvironmentImageSourceCard
          key={`image-source:${environment.id}`}
          projectId={project.id}
          environmentId={environment.id}
        />
      )}

      <ProjectIpAccessCard
        key={`ip-access:${environment.id}`}
        projectId={project.id}
        projectSlug={project.slug}
        environmentId={environment.id}
        scopeName={environment.name}
      />

      <InternalAccessCard
        key={`internal-access:${environment.id}`}
        projectId={project.id}
        projectName={project.name}
        projectSlug={project.slug}
        environmentId={environment.id}
        environmentName={environment.name}
        environmentSlug={environment.slug}
      />

      <EnvironmentIngressCard
        key={`ingress:${environment.id}`}
        projectId={project.id}
        environmentId={environment.id}
      />

      <EnvironmentPublicPortsCard
        key={`public-ports:${environment.id}`}
        project={project}
        environment={environment}
      />

      <CredentialDeliveryCard
        key={`credential-delivery:${environment.id}`}
        projectId={project.id}
        environmentId={environment.id}
      />

      <EnvironmentPostgresLoginCard
        key={`postgres-login:${environment.id}`}
        projectId={project.id}
        environmentId={environment.id}
      />

      <EnvironmentEgressCard
        key={`egress-profile:${environment.id}`}
        projectId={project.id}
        environmentId={environment.id}
      />

      <OutboundRecordingCard
        key={`egress-recording:${environment.id}`}
        workload={environmentEgress(project.id, environment.id)}
      />
      <OutboundActivityCard
        key={`egress-activity:${environment.id}`}
        workload={environmentEgress(project.id, environment.id)}
        action={
          isInstanceAdmin ? (
            <Button asChild variant="outline" size="sm">
              <Link
                to={`/settings/network-policy?kind=deployment&id=${environment.id}`}
              >
                Build allow-list
              </Link>
            </Button>
          ) : undefined
        }
      />

      <EnvironmentContainerExecCard
        key={`container-exec:${environment.id}`}
        projectId={project.id}
        environment={environment}
        onUpdate={storeSavedEnvironment}
      />

      <EnvironmentVolumesCard
        key={`volumes:${environment.id}`}
        environmentId={environment.id}
        project={project}
      />

      <SubdomainCard
        key={`${environment.id}:${
          (environment as EnvironmentResponse & { subdomain?: string })
            .subdomain ?? environment.main_url
        }`}
        project={project}
        environment={environment}
        onUpdate={() => {
          queryClient.invalidateQueries({ queryKey: ['environment'] })
          queryClient.invalidateQueries({ queryKey: ['environments'] })
          // The line above the field names the address that was renamed.
          queryClient.invalidateQueries({
            queryKey: getEnvironmentReachabilityQueryKey({
              path: { project_id: project.id, environment_id: environment.id },
            }),
          })
        }}
      />

      <PurgeAssetCacheCard
        projectId={project.id}
        environmentId={environmentId}
        environmentName={environment.name}
      />

      <SettingsSection
        id="setting-environment-danger-zone"
        title="Danger zone"
        icon={Trash2}
        description="Permanently delete this environment and everything in it. This cannot be undone."
      >
        <div className="space-y-4">
          {isProduction && (
            <p className="text-sm text-muted-foreground">
              The production environment cannot be deleted, so its data is never
              lost by accident.
            </p>
          )}
          <Button
            variant="destructive"
            disabled={isProduction}
            className="w-full sm:w-auto"
            onClick={() => setShowDeleteConfirm(true)}
          >
            <Trash2 className="h-4 w-4 mr-2" />
            Delete environment
          </Button>
          <ConfirmDeleteDialog
            open={showDeleteConfirm}
            onOpenChange={setShowDeleteConfirm}
            confirmLabel="Delete environment"
            resourceType="environment"
            resourceName={environment.name}
            consequences="All configurations, deployments, and data associated with it are removed."
            isPending={removeEnvironmentMutation.isPending}
            onConfirm={() =>
              removeEnvironmentMutation.mutate({
                path: {
                  project_id: project.id || 0,
                  env_id: Number(environmentId),
                },
              })
            }
          />
        </div>
      </SettingsSection>
    </div>
  )
}
