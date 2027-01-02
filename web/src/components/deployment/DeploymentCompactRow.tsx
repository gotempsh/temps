// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { DeploymentResponse, type SourceType } from '@/api/client'
import { getDeploymentOptions } from '@/api/client/@tanstack/react-query.gen'
import { Avatar, AvatarFallback, AvatarImage } from '@/components/ui/avatar'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { useQuery } from '@tanstack/react-query'
import {
  ArrowUpRight,
  CheckCircle2,
  Container,
  FileArchive,
  GitBranch,
  GitCommit,
  MoreHorizontal,
  Package,
  RefreshCw,
  RotateCcw,
  X,
} from 'lucide-react'
import { useEffect } from 'react'
import { failureStageLabel } from '@/lib/deployment-failure-guidance'
import { canRollbackTo } from '@/lib/deployment-rollback'
import { deploymentSourceSummary } from '@/lib/deployment-source-summary'
import { isActiveDeploymentStatus } from '@/lib/recent-deployments'
import { TimeAgo } from '../utils/TimeAgo'
import { DeploymentStatusBadge } from './DeploymentStatusBadge'

/** How often a row asks about a deployment that is still in progress. */
const ROW_POLL_MS = 2000

interface DeploymentCompactRowProps {
  deployment: DeploymentResponse
  onRedeploy?: () => void
  onCancel?: () => void
  onRollback?: () => void
  onPromote?: () => void
  onDeploymentUpdate?: (updatedDeployment: DeploymentResponse) => void
  projectSourceType?: SourceType
}

export default function DeploymentCompactRow({
  deployment: initialDeployment,
  onRedeploy,
  onCancel,
  onRollback,
  onPromote,
  onDeploymentUpdate,
  projectSourceType,
}: DeploymentCompactRowProps) {
  const inProgress = isActiveDeploymentStatus(initialDeployment.status)
  const { data: refreshedDeployment } = useQuery({
    ...getDeploymentOptions({
      path: {
        deployment_id: initialDeployment.id,
        project_id: initialDeployment.project_id,
      },
    }),
    enabled: inProgress,
    // React Query pauses an interval in a hidden tab; the focus refetch brings
    // the row up to date as soon as the tab is shown again.
    refetchInterval: (query) =>
      isActiveDeploymentStatus(
        query.state.data?.status ?? initialDeployment.status
      )
        ? ROW_POLL_MS
        : false,
    refetchOnWindowFocus: true,
  })

  // Once the list says the deployment is over, nothing refreshes the row's own
  // copy any more, so the list's is the newer one.
  const deployment = inProgress
    ? (refreshedDeployment ?? initialDeployment)
    : initialDeployment
  const source = deploymentSourceSummary(deployment, projectSourceType)

  useEffect(() => {
    if (refreshedDeployment) onDeploymentUpdate?.(refreshedDeployment)
  }, [refreshedDeployment, onDeploymentUpdate])

  return (
    <div className="grid grid-cols-[minmax(0,1fr)_28px] items-start gap-x-3 gap-y-2 p-4 sm:grid-cols-[minmax(0,1fr)_auto_28px]">
      {/* Primary line: id + status + env + current */}
      <div className="min-w-0">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <span className="font-medium text-sm">#{deployment.id}</span>
          <DeploymentStatusBadge
            deployment={deployment}
            className="text-xs px-2 py-0 h-6"
          />
          <Badge
            variant="secondary"
            className="min-w-0 max-w-full text-xs px-2 py-0 h-6"
          >
            <span className="truncate" title={deployment.environment.name}>
              {deployment.environment.name}
            </span>
          </Badge>
          {deployment.is_current && (
            <Badge className="bg-green-600 hover:bg-green-700 flex shrink-0 items-center gap-1 text-xs px-2 py-0 h-6">
              <CheckCircle2 className="h-2.5 w-2.5" />
              Current
            </Badge>
          )}
        </div>
        {deployment.status === 'failed' && deployment.failure && (
          <p
            className="mt-1 truncate text-xs text-destructive"
            title={deployment.failure.remediation}
          >
            {failureStageLabel(deployment.failure.stage)} ·{' '}
            {deployment.failure.title}
          </p>
        )}
      </div>

      {/* Meta line: source info — takes remaining space, truncates */}
      <div className="col-start-1 row-start-2 min-w-0 text-xs text-muted-foreground">
        <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
          {source.kind === 'git' ? (
            <>
              {source.branch && (
                <div className="flex shrink-0 items-center gap-1">
                  <GitBranch className="h-3 w-3" />
                  <span
                    className="max-w-[160px] truncate"
                    title={source.branch}
                  >
                    {source.branch}
                  </span>
                </div>
              )}
              {source.commit && (
                <div className="flex shrink-0 items-center gap-1">
                  <GitCommit className="h-3 w-3" />
                  <span className="font-mono">{source.commit.slice(0, 7)}</span>
                </div>
              )}
              {source.message && (
                <span className="min-w-0 truncate" title={source.message}>
                  {source.message}
                </span>
              )}
            </>
          ) : (
            <div className="flex min-w-0 items-center gap-1.5">
              {source.kind === 'docker_image' ? (
                <Container className="h-3.5 w-3.5 shrink-0" />
              ) : source.kind === 'manual' ? (
                <Package className="h-3.5 w-3.5 shrink-0" />
              ) : (
                <FileArchive className="h-3.5 w-3.5 shrink-0" />
              )}
              <span className="shrink-0 font-medium text-foreground/80">
                {source.label}
              </span>
              {source.detail && (
                <span
                  className="min-w-0 truncate font-mono"
                  title={source.detail}
                >
                  {source.detail}
                </span>
              )}
            </div>
          )}
        </div>
      </div>

      {/* Created by + time */}
      <div className="col-start-1 row-start-3 flex min-w-0 items-center gap-2 sm:col-start-2 sm:row-start-1 sm:self-center">
        {deployment.commit_author && (
          <Avatar className="h-5 w-5 shrink-0">
            <AvatarImage
              src={deployment.commit_author || '/placeholder.svg'}
              alt={deployment.commit_author!}
            />
            <AvatarFallback className="text-[9px]">
              {deployment.commit_author?.slice(0, 1).toUpperCase()}
            </AvatarFallback>
          </Avatar>
        )}
        <div className="min-w-0">
          <span className="text-xs text-muted-foreground whitespace-nowrap">
            <TimeAgo date={deployment.created_at} />
          </span>
        </div>
      </div>

      <div className="col-start-2 row-start-1 flex justify-end sm:col-start-3 sm:row-span-2 sm:self-center">
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button
              variant="ghost"
              size="icon"
              className="h-7 w-7"
              onClick={(e) => {
                e.preventDefault()
                e.stopPropagation()
              }}
            >
              <MoreHorizontal className="h-3.5 w-3.5" />
              <span className="sr-only">Open menu</span>
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            {(deployment.status === 'running' ||
              deployment.status === 'pending') && (
              <DropdownMenuItem
                onClick={(e) => {
                  e.preventDefault()
                  onCancel?.()
                }}
              >
                <X className="mr-2 h-4 w-4" />
                Cancel
              </DropdownMenuItem>
            )}
            <DropdownMenuItem
              onClick={(e) => {
                e.preventDefault()
                onRedeploy?.()
              }}
            >
              <RefreshCw className="mr-2 h-4 w-4" />
              Redeploy
            </DropdownMenuItem>
            {canRollbackTo(deployment) && (
              <DropdownMenuItem
                onClick={(e) => {
                  e.preventDefault()
                  onRollback?.()
                }}
              >
                <RotateCcw className="mr-2 h-4 w-4" />
                Rollback to this
              </DropdownMenuItem>
            )}
            {(deployment.status === 'superseded' ||
              deployment.status === 'completed') && (
              <DropdownMenuItem
                onClick={(e) => {
                  e.preventDefault()
                  onPromote?.()
                }}
              >
                <ArrowUpRight className="mr-2 h-4 w-4" />
                Promote to...
              </DropdownMenuItem>
            )}
          </DropdownMenuContent>
        </DropdownMenu>
      </div>
    </div>
  )
}
