// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ContainerInfoResponse, ProjectResponse } from '@/api/client'
import {
  listContainerHistoryOptions,
  listContainersOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { containerRuntime } from '@/components/containers/container-runtime'
import { ContainerActionDialog } from '@/components/containers/ContainerActionDialog'
import { ContainerDetail } from '@/components/containers/ContainerDetail'
import { ContainerHeaderBar } from '@/components/containers/ContainerHeaderBar'
import {
  resolveContainerTab,
  type ContainerTab,
} from '@/components/containers/container-tab'
import { Skeleton } from '@/components/ui/skeleton'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowLeft } from 'lucide-react'
import { useState } from 'react'
import { Link, useNavigate, useParams, useSearchParams } from 'react-router'

const STATUS_CHECK_INTERVAL_MS = 10_000

interface ContainerDetailPageProps {
  project: ProjectResponse
}

export function ContainerDetailPage({ project }: ContainerDetailPageProps) {
  const { containerId } = useParams<{ containerId: string }>()
  const [searchParams, setSearchParams] = useSearchParams()
  const navigate = useNavigate()
  const queryClient = useQueryClient()

  const environmentId = searchParams.get('env') || ''
  const deploymentId = Number(searchParams.get('deployment')) || null
  const selectedTab = resolveContainerTab(searchParams.get('tab'))

  const [actionType, setActionType] = useState<
    'start' | 'stop' | 'restart' | null
  >(null)

  const currentContainersOptions = listContainersOptions({
    path: {
      project_id: project.id,
      environment_id: parseInt(environmentId || '0'),
    },
  })
  const refreshCurrentContainers = () =>
    queryClient.invalidateQueries({
      queryKey: currentContainersOptions.queryKey,
    })
  const currentContainersQuery = useQuery({
    ...currentContainersOptions,
    enabled: !!environmentId && deploymentId === null,
    staleTime: 5000,
    // The terminal opens once the container runs, whoever starts it.
    refetchInterval:
      selectedTab === 'terminal' ? STATUS_CHECK_INTERVAL_MS : false,
  })
  const retainedContainersQuery = useQuery({
    ...listContainerHistoryOptions({
      path: {
        project_id: project.id,
        environment_id: parseInt(environmentId || '0'),
      },
      query: {
        deployment_id: deploymentId ?? undefined,
        limit: 20,
      },
    }),
    enabled: !!environmentId && deploymentId !== null,
    staleTime: 5000,
  })

  const isLoading =
    deploymentId === null
      ? currentContainersQuery.isLoading
      : retainedContainersQuery.isLoading

  const containers: ContainerInfoResponse[] =
    deploymentId === null
      ? (currentContainersQuery.data?.containers ?? [])
      : (retainedContainersQuery.data?.containers.map((container) => ({
          container_id: container.container_id,
          container_name: container.container_name,
          created_at: container.deployed_at,
          finished_at: container.finished_at,
          image_name: 'Compose candidate',
          service_name: container.service_name,
          status: container.finished_at ? 'exited' : 'retained',
        })) ?? [])
  const selectedContainer =
    containers.find((c) => c.container_id === containerId) ?? null

  const handleTabChange = (tab: ContainerTab) => {
    searchParams.set('tab', tab)
    setSearchParams(searchParams, { replace: true })
    // Whether it can open must not wait for the next check.
    if (tab === 'terminal') void refreshCurrentContainers()
  }

  const handleSelectContainer = (id: string) => {
    const deploymentQuery = deploymentId ? `&deployment=${deploymentId}` : ''
    navigate(
      `/projects/${project.slug}/environments/containers/${id}?env=${environmentId}&tab=${selectedTab}${deploymentQuery}`
    )
  }

  const backHref = `/projects/${project.slug}/environments`

  if (!environmentId) {
    return (
      <div className="p-6">
        <p className="text-sm text-muted-foreground">
          Missing environment. <Link to={backHref}>Go back</Link>.
        </p>
      </div>
    )
  }

  if (isLoading) {
    return (
      <div className="flex flex-col h-full">
        <div className="w-full px-4 sm:px-6 lg:px-8 pt-5">
          <Skeleton className="h-5 w-48 mb-4" />
          <Skeleton className="h-10 w-72" />
        </div>
      </div>
    )
  }

  if (!selectedContainer) {
    return (
      <div className="w-full px-4 sm:px-6 lg:px-8 pt-5">
        <Link
          to={backHref}
          className="inline-flex items-center gap-1.5 text-sm text-neutral-600 hover:text-neutral-900 dark:text-neutral-400 dark:hover:text-white"
        >
          <ArrowLeft className="size-4" aria-hidden="true" />
          Containers
        </Link>
        <div className="mt-6 flex flex-col items-center justify-center h-72 rounded-lg border border-neutral-950/10 bg-neutral-50 p-6 dark:border-white/10 dark:bg-white/5">
          <p className="text-sm font-semibold text-neutral-900 dark:text-white">
            Container not found
          </p>
          <p className="mt-1 text-sm text-neutral-600 dark:text-neutral-400">
            It may have been removed or it belongs to a different environment.
          </p>
        </div>
      </div>
    )
  }

  return (
    <div className="flex flex-col h-full bg-white dark:bg-neutral-950">
      <div className="w-full px-4 sm:px-6 lg:px-8 pt-5">
        <Link
          to={backHref}
          className="inline-flex items-center gap-1.5 text-sm text-neutral-600 hover:text-neutral-900 dark:text-neutral-400 dark:hover:text-white"
        >
          <ArrowLeft className="size-4" aria-hidden="true" />
          Containers
        </Link>
      </div>

      <ContainerHeaderBar
        projectId={project.id.toString()}
        environmentId={environmentId}
        containers={containers}
        selectedContainer={selectedContainer}
        onSelect={handleSelectContainer}
        tab={selectedTab}
        onTabChange={handleTabChange}
        onAction={setActionType}
        actionsEnabled={deploymentId === null}
      />

      <div className="flex-1 overflow-auto">
        {/* Logs and terminal fill the page; configuration is a padded form. */}
        <div
          className={
            selectedTab === 'configuration'
              ? 'w-full px-4 py-6 sm:px-6 sm:py-8 lg:px-8'
              : 'h-full'
          }
        >
          <ContainerDetail
            projectId={project.id.toString()}
            environmentId={environmentId}
            containerId={selectedContainer.container_id}
            tab={selectedTab}
            isRunning={selectedContainer.status === 'running'}
            runtime={containerRuntime(selectedContainer)}
          />
        </div>
      </div>

      {deploymentId === null && (
        <ContainerActionDialog
          projectId={project.id.toString()}
          environmentId={environmentId}
          action={actionType}
          containerId={selectedContainer.container_id}
          onClose={() => setActionType(null)}
          onSuccess={() => void refreshCurrentContainers()}
        />
      )}
    </div>
  )
}
