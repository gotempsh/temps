// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { DeploymentResponse, ProjectResponse } from '@/api/client'
import {
  cancelDeploymentMutation,
  deployFromImageMutation,
  deployFromStaticMutation,
  getDeploymentOptions,
  getDeploymentQueryKey,
  getFailureReportPreviewOptions,
  getDeploymentJobsOptions,
  getDeploymentJobsQueryKey,
  pauseDeploymentMutation,
  resumeDeploymentMutation,
  rollbackToDeploymentMutation,
  sendFailureReportMutation,
  triggerProjectPipelineMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { ComposeCheckAction } from '@/components/deployments/ComposeCheckAction'
import { DeploymentContainerLogs } from '@/components/deployments/DeploymentContainerLogs'
import { DeploymentStages } from '@/components/deployments/DeploymentStages'
import { RedeploymentModal } from '@/components/deployments/RedeploymentModal'
import { RetainedFailedContainers } from '@/components/deployments/RetainedFailedContainers'
import { RollbackToLastSuccessful } from '@/components/deployments/RollbackToLastSuccessful'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { DeploymentImpactCard } from '@/components/deployments/DeploymentImpactCard'
import { servedTraffic } from '@/components/deployments/deployment-impact'
import { RefreshButton } from '@/components/ui/refresh-button'
import { CopyButton } from '@/components/ui/copy-button'
import { DeployedImage } from '@/components/deployments/DeployedImage'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from '@/components/ui/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Skeleton } from '@/components/ui/skeleton'
import { Textarea } from '@/components/ui/textarea'
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import {
  failedDeploymentImageRef,
  containerSecurityHref,
  failureSettingsLink,
  failureStageLabel,
  failureTimeoutSummary,
} from '@/lib/deployment-failure-guidance'
import { EntrypointCapabilityFix } from '@/components/deployments/EntrypointCapabilityFix'
import { deploymentFailureSummary } from '@/lib/deployment-failure-summary'
import {
  canRollbackTo,
  deploymentMenuHasActions,
} from '@/lib/deployment-rollback'
import {
  canRedeploySameSource,
  deploymentRedeployPlan,
  resolveDeploymentSourceType,
} from '@/lib/deployment-source-summary'
import { historicalImageRuntime } from '@/lib/template-runtime-defaults'
import { ReloadableImage } from '@/components/utils/ReloadableImage'
import GithubIcon from '@/icons/Github'
import { usePageSubject } from '@/components/agent-handoff/page-subject'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useScreenshotsEnabled } from '@/hooks/useScreenshotsEnabled'
import { writeToClipboard } from '@/lib/clipboard'
import { formatMicrocores } from '@/lib/cpu-format'
import {
  displayUrl,
  normalizeUrl,
  resolvePrimaryUrl,
} from '@/lib/deployment-url'
import { cn } from '@/lib/utils'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  AlertTriangle,
  ArrowLeft,
  Camera,
  Check,
  CheckCircle2,
  ChevronsUpDown,
  Clock,
  ExternalLink,
  GitBranch,
  GitCommitHorizontal,
  Globe,
  MoreVertical,
  Pause,
  Play,
  RotateCcw,
  RotateCw,
  Send,
  X,
} from 'lucide-react'
import { useEffect, useState, type ReactNode } from 'react'
import { Link, useNavigate, useParams } from 'react-router'
import { toast } from 'sonner'
import { announceOperation } from '@/components/operations/operations-tray-store'
import { isOnServerComputer } from '@/lib/reach-summary'
import { isLocalOnlyUrl } from '@/lib/reachability'
import { ReachabilityWarningBanner } from '@/components/reachability/ReachabilityWarningBanner'
import { RootUserBadge } from '@/components/deployments/RootUserBadge'

type BadgeVariant =
  'default' | 'secondary' | 'destructive' | 'success' | 'warning' | 'outline'

function statusBadgeVariant(status: string): BadgeVariant {
  switch (status) {
    case 'completed':
      return 'success'
    case 'failed':
      return 'destructive'
    case 'cancelled':
      return 'outline'
    default:
      return 'secondary'
  }
}

function formatDurationMs(ms?: number | null): string | null {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return null
  const totalSeconds = Math.round(ms / 1000)
  const minutes = Math.floor(totalSeconds / 60)
  const seconds = totalSeconds % 60
  return minutes > 0 ? `${minutes}m ${seconds}s` : `${seconds}s`
}

/** The time between two ISO 8601 instants, as "Xm Ys". */
function formatRange(start: string, end: string): string {
  const totalSeconds = Math.max(
    0,
    Math.round((Date.parse(end) - Date.parse(start)) / 1000)
  )
  const minutes = Math.floor(totalSeconds / 60)
  const seconds = totalSeconds % 60
  return `${minutes}m ${seconds}s`
}

interface UrlEntry {
  url: string
  display: string
  kind: 'primary' | 'preview' | 'service'
  /** Compose service and port, for `service` entries. */
  service?: { name: string; port: number }
}

function buildUrlEntries(
  deployment: DeploymentResponse,
  primaryUrl: string | null
): UrlEntry[] {
  const entries: UrlEntry[] = []
  const seen = new Set<string>()
  // A name that opens only on the server's own computer is no link here
  // unless the reader sits at it.
  const opensHere = (url: string) =>
    isOnServerComputer() || !isLocalOnlyUrl(url)
  if (primaryUrl) {
    entries.push({
      url: primaryUrl,
      display: displayUrl(primaryUrl),
      kind: 'primary',
    })
    seen.add(primaryUrl)
  }
  deployment.environment.domains?.forEach((domain) => {
    // Same scheme validation as the primary URL. These entries are rendered as
    // links too, and custom domains reach this array as raw user-supplied
    // strings, so the weaker `startsWith('http')` test used to let
    // `httpfoo://` and `//evil.com` through to an href.
    const url = normalizeUrl(domain)
    if (!url || seen.has(url) || !opensHere(url)) return
    seen.add(url)
    entries.push({ url, display: displayUrl(domain), kind: 'preview' })
  })
  // Public Docker Compose service ports. The first one is normally served at
  // the environment URL itself (already listed above); every other public port
  // has its own hostname and is only reachable through these links.
  deployment.environment.service_urls?.forEach((route) => {
    const url = normalizeUrl(route.url)
    if (!url || !opensHere(url)) return
    if (seen.has(url)) {
      // Name the service behind an already-listed URL (normally the primary).
      const existing = entries.find((entry) => entry.url === url)
      if (existing && !existing.service) {
        existing.service = { name: route.service, port: route.port }
      }
      return
    }
    seen.add(url)
    entries.push({
      url,
      display: displayUrl(route.url),
      kind: 'service',
      service: { name: route.service, port: route.port },
    })
  })
  return entries
}

interface StatItem {
  label: string
  value: ReactNode
}

function buildSummaryStats(deployment: DeploymentResponse): StatItem[] {
  const md = deployment.metadata
  const stats: StatItem[] = []
  const buildTime = formatDurationMs(md?.buildDurationMs)
  if (buildTime) stats.push({ label: 'Build time', value: buildTime })
  const deployTime = formatDurationMs(md?.deploymentDurationMs)
  if (deployTime) stats.push({ label: 'Deploy time', value: deployTime })
  if (deployment.finished_at) {
    stats.push({
      label: 'Total',
      value: formatRange(deployment.created_at, deployment.finished_at),
    })
  }
  return stats
}

function Field({
  label,
  value,
  mono = false,
}: {
  label: string
  value: ReactNode
  mono?: boolean
}) {
  return (
    <div className="space-y-0.5">
      <dt className="text-sm font-medium text-foreground">{label}</dt>
      <dd
        className={cn(
          'break-words text-sm text-muted-foreground',
          mono && 'font-mono'
        )}
      >
        {value}
      </dd>
    </div>
  )
}

function screenshotSrc(location: string): string {
  return `/api/files${location.startsWith('/') ? location : '/' + location}`
}

interface CommitUrls {
  commit: string | null
  branch: string | null
}

interface RepoWebBase {
  base: string
  isGitlab: boolean
}

// Best-effort derivation of the repository's web base URL so the commit hash and
// branch can deep-link back to the git provider. Falls back to plain text when we
// can't confidently build a URL.
function deriveRepoWebBase(project: ProjectResponse): RepoWebBase | null {
  const gitUrl = project.git_url
  if (gitUrl) {
    const https = gitUrl.match(/^https?:\/\/([^/]+)\/(.+?)(?:\.git)?\/?$/i)
    if (https)
      return {
        base: `https://${https[1]}/${https[2]}`,
        isGitlab: /gitlab/i.test(https[1]),
      }
    const scp = gitUrl.match(/^[^@]+@([^:]+):(.+?)(?:\.git)?\/?$/i)
    if (scp)
      return {
        base: `https://${scp[1]}/${scp[2]}`,
        isGitlab: /gitlab/i.test(scp[1]),
      }
    const ssh = gitUrl.match(/^ssh:\/\/[^@]+@([^/]+)\/(.+?)(?:\.git)?\/?$/i)
    if (ssh)
      return {
        base: `https://${ssh[1]}/${ssh[2]}`,
        isGitlab: /gitlab/i.test(ssh[1]),
      }
  }
  if (project.repo_owner && project.repo_name) {
    // No raw clone URL to sniff a host from. A non-null `gitlab_webhook_id` is
    // the one signal the frontend actually has that this project is wired up
    // through a GitLab provider connection (it's only ever set by
    // install_gitlab_webhook_for_connection); anything else defaults to
    // GitHub, the common case for connections without a raw git_url.
    const isGitlab = project.gitlab_webhook_id != null
    const host = isGitlab ? 'https://gitlab.com' : 'https://github.com'
    return {
      base: `${host}/${project.repo_owner}/${project.repo_name}`,
      isGitlab,
    }
  }
  return null
}

function commitWebUrls(
  project: ProjectResponse,
  deployment: DeploymentResponse
): CommitUrls {
  let resolved = deriveRepoWebBase(project)
  if (!resolved) {
    const gpe = deployment.metadata?.gitPushEvent
    if (gpe?.owner && gpe?.repo) {
      const isGitlab = project.gitlab_webhook_id != null
      const host = isGitlab ? 'https://gitlab.com' : 'https://github.com'
      resolved = { base: `${host}/${gpe.owner}/${gpe.repo}`, isGitlab }
    }
  }
  if (!resolved) return { commit: null, branch: null }
  const { base, isGitlab } = resolved
  const commitSeg = isGitlab ? '/-/commit/' : '/commit/'
  const treeSeg = isGitlab ? '/-/tree/' : '/tree/'
  return {
    commit: deployment.commit_hash
      ? `${base}${commitSeg}${deployment.commit_hash}`
      : null,
    branch: deployment.branch
      ? `${base}${treeSeg}${encodeURIComponent(deployment.branch)}`
      : null,
  }
}

function isComposeProject(project: ProjectResponse): boolean {
  const preset = project.preset ?? ''
  return preset === 'docker-compose' || preset === 'dockercompose'
}

interface OverviewActions {
  onRedeploy: () => void
  onCancel: () => void
  onPause: () => void
  onResume: () => void
  onRollback: () => void
  cancelPending: boolean
  pausePending: boolean
  resumePending: boolean
  rollbackPending: boolean
}

interface OverviewProps {
  project: ProjectResponse
  deployment: DeploymentResponse
  primaryUrl: string | null
  urlEntries: UrlEntry[]
  buildStats: StatItem[]
  isLive: boolean
  screenshotsEnabled: boolean
  commitUrls: CommitUrls
  actions: OverviewActions
}

// ---------------------------------------------------------------------------
// Overview building blocks
// ---------------------------------------------------------------------------

function StatusBadges({
  deployment,
  isLive,
}: {
  deployment: DeploymentResponse
  isLive: boolean
}) {
  const md = deployment.metadata
  return (
    <div className="flex flex-wrap items-center gap-2">
      <Badge
        variant={statusBadgeVariant(deployment.status)}
        className="capitalize"
      >
        {deployment.status}
      </Badge>
      {deployment.is_current && (
        <Badge variant="success" className="gap-1 py-1 pl-1.5 pr-2.5">
          <CheckCircle2 className="h-3.5 w-3.5" />
          Current
        </Badge>
      )}
      {deployment.environment && (
        <Badge variant="outline" className="capitalize">
          {deployment.environment.name}
        </Badge>
      )}
      {md?.deploymentSourceType === 'manual' && (
        <Badge variant="outline">Manual deploy</Badge>
      )}
      <RootUserBadge
        runsAsRoot={deployment.runs_as_root}
        imageUser={deployment.image_user}
      />
      {md?.labels?.map((label) => (
        <Badge key={label} variant="secondary">
          {label}
        </Badge>
      ))}
      {isLive && (
        <span className="inline-flex items-center gap-1.5 text-sm text-muted-foreground">
          <span className="h-2 w-2 animate-pulse rounded-full bg-orange-500" />
          Live
        </span>
      )}
    </div>
  )
}

function VisitButton({
  url,
  label = 'Visit',
  full = false,
  className,
}: {
  url: string
  label?: string
  full?: boolean
  className?: string
}) {
  return (
    <Button asChild className={cn(full && 'w-full', className)}>
      <a href={url} target="_blank" rel="noreferrer">
        {label}
        <ExternalLink className="h-4 w-4" />
      </a>
    </Button>
  )
}

function SecondaryActions({
  deployment,
  actions,
}: {
  deployment: DeploymentResponse
  actions: OverviewActions
}) {
  const showMenu = deploymentMenuHasActions(deployment)
  return (
    <>
      <Button variant="outline" onClick={actions.onRedeploy} title="Redeploy">
        <RotateCw className="h-4 w-4" />
        <span className="max-sm:sr-only">Redeploy</span>
      </Button>
      {showMenu && (
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button variant="outline" size="icon" title="More actions">
              <MoreVertical className="h-4 w-4" />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            {(deployment.status === 'running' ||
              deployment.status === 'pending') && (
              <DropdownMenuItem
                onClick={actions.onCancel}
                disabled={actions.cancelPending}
              >
                <X className="mr-2 h-4 w-4" />
                Cancel deployment
              </DropdownMenuItem>
            )}
            {deployment.status === 'completed' && (
              <DropdownMenuItem
                onClick={actions.onPause}
                disabled={actions.pausePending}
              >
                <Pause className="mr-2 h-4 w-4" />
                Pause deployment
              </DropdownMenuItem>
            )}
            {canRollbackTo(deployment) && (
              <DropdownMenuItem
                onClick={actions.onRollback}
                disabled={actions.rollbackPending}
              >
                <RotateCcw className="mr-2 h-4 w-4" />
                Rollback to this
              </DropdownMenuItem>
            )}
            {deployment.status === 'paused' && (
              <DropdownMenuItem
                onClick={actions.onResume}
                disabled={actions.resumePending}
              >
                <Play className="mr-2 h-4 w-4" />
                Resume deployment
              </DropdownMenuItem>
            )}
          </DropdownMenuContent>
        </DropdownMenu>
      )}
    </>
  )
}

// Top-level failure/cancellation banner shown directly under the header for
// deployments that didn't succeed. Failed deployments also carry a server-side
// classification (stage, code, concrete fix and the settings page that fixes
// it), which leads the banner; the raw error stays one click away.
export function CancelledReason({
  deployment,
  projectSlug,
  onEditImage,
  onRedeploySameSource,
}: {
  deployment: DeploymentResponse
  projectSlug: string
  /** Opens the redeploy dialog, where a registry image can be edited. */
  onEditImage?: () => void
  /** Redeploys this deployment's source unchanged, for a one-click fix. */
  onRedeploySameSource?: () => Promise<void>
}) {
  // The user's choice belongs to the deployment it was made on: opening a
  // different deployment falls back to that failure's own default, while
  // refreshes of the same deployment keep the choice.
  const [expandedChoice, setExpandedChoice] = useState<{
    deploymentId: number
    expanded: boolean
  }>()
  const expandedByUser =
    expandedChoice?.deploymentId === deployment.id
      ? expandedChoice.expanded
      : undefined
  const isExpanded =
    expandedByUser ??
    (deployment.failure?.code === 'container_exited' ||
      deployment.failure?.code === 'out_of_memory' ||
      // The error is the commands to run.
      deployment.failure?.code === 'compose_volumes_in_checkout')
  if (!deployment.cancelled_reason) return null
  const isCancelled = deployment.status === 'cancelled'
  const failureReason = deploymentFailureSummary(deployment.cancelled_reason)
  const failure = isCancelled ? null : deployment.failure
  const settingsLink = failure
    ? failureSettingsLink(failure.settings_section, projectSlug)
    : null
  const timeoutSummary = failure ? failureTimeoutSummary(failure) : null
  const failedImageRef = failedDeploymentImageRef(
    failure,
    deployment.metadata?.externalImageRef
  )
  return (
    <div
      className="flex items-start gap-2.5 rounded-lg border border-destructive/30 bg-destructive/5 p-4"
      data-testid="deployment-failure-banner"
    >
      <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-destructive" />
      <div className="min-w-0 flex-1 space-y-2">
        <div className="flex flex-wrap items-center gap-2">
          <p className="text-sm font-medium text-destructive">
            {isCancelled
              ? 'Deployment cancelled'
              : failure
                ? `Deployment failed: ${failure.title}`
                : 'Deployment failed'}
          </p>
          {failure && (
            <Badge
              variant="outline"
              className="border-destructive/30 text-destructive"
              data-testid="deployment-failure-stage"
            >
              {failureStageLabel(failure.stage)}
            </Badge>
          )}
          {failure && failure.code !== 'unknown' && (
            // Opaque surface, not another destructive/10 tint: the banner it sits
            // in is already tinted, and stacked tints measured 4.35:1.
            <code className="rounded border border-destructive/30 bg-background px-1.5 py-0.5 text-xs text-destructive">
              {failure.code}
            </code>
          )}
        </div>
        {failure && (
          <div className="space-y-1.5" data-testid="deployment-failure-fix">
            <p className="text-sm text-foreground">
              <span className="font-medium">How to fix: </span>
              {failure.remediation}
            </p>
            {(timeoutSummary || failure.failed_job) && (
              <p className="text-xs text-muted-foreground">
                {[
                  failure.failed_job
                    ? `Failed step: ${failure.failed_job}`
                    : null,
                  timeoutSummary,
                ]
                  .filter(Boolean)
                  .join(' · ')}
              </p>
            )}
            {failedImageRef && (
              <p
                className="text-xs text-muted-foreground"
                data-testid="deployment-failure-image"
              >
                Image:{' '}
                <code className="break-all rounded bg-muted px-1 py-0.5 font-mono text-foreground">
                  {failedImageRef}
                </code>
              </p>
            )}
            {failure.suggested_fix && (
              <EntrypointCapabilityFix
                key={deployment.id}
                projectId={deployment.project_id}
                fix={failure.suggested_fix}
                settingsHref={containerSecurityHref(projectSlug)}
                onRedeploy={onRedeploySameSource}
              />
            )}
            <div className="flex flex-wrap gap-2">
              {failedImageRef && onEditImage && (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  className="h-7"
                  onClick={onEditImage}
                >
                  Edit image and redeploy
                </Button>
              )}
              {settingsLink && (
                <Button asChild variant="outline" size="sm" className="h-7">
                  <Link to={settingsLink.href}>
                    Open {settingsLink.label}
                    <ExternalLink className="ml-1.5 h-3 w-3" />
                  </Link>
                </Button>
              )}
            </div>
          </div>
        )}
        {deployment.status === 'failed' && (
          <RollbackToLastSuccessful
            deployment={deployment}
            projectSlug={projectSlug}
          />
        )}
        <div>
          {failure && (
            <p className="text-xs font-medium text-muted-foreground">Error</p>
          )}
          <p className="whitespace-pre-wrap break-words text-sm text-destructive">
            {isExpanded ? failureReason.fullReason : failureReason.summary}
          </p>
          {failureReason.hasMore && (
            <Button
              type="button"
              variant="link"
              size="sm"
              className="mt-1 h-auto p-0 text-xs text-destructive underline-offset-4"
              aria-expanded={isExpanded}
              onClick={() =>
                setExpandedChoice({
                  deploymentId: deployment.id,
                  expanded: !isExpanded,
                })
              }
            >
              {isExpanded ? 'Collapse error' : 'Show full error'}
            </Button>
          )}
        </div>
      </div>
    </div>
  )
}

// "Help us fix this" — offered only for a genuinely failed deployment (not a
// user-initiated cancel). Finds the failed job, then offers to send a
// redacted, user-editable copy of its trace to the Temps team, or to copy it
// for a pre-filled GitHub issue instead.
function DeployFailureReport({
  project,
  deployment,
}: {
  project: ProjectResponse
  deployment: DeploymentResponse
}) {
  const [isDialogOpen, setIsDialogOpen] = useState(false)
  // `null` until the user types — the textarea then falls back to the fetched
  // preview, so we never need an effect to "seed" state from the query.
  const [editedText, setEditedText] = useState<string | null>(null)

  const isFailed = deployment.status === 'failed'

  const { data: jobsData } = useQuery({
    ...getDeploymentJobsOptions({
      path: { project_id: project.id, deployment_id: deployment.id },
    }),
    enabled: isFailed,
  })
  const failedJob = jobsData?.jobs.find((job) => job.status === 'failure')

  const previewQuery = useQuery({
    ...getFailureReportPreviewOptions({
      path: {
        project_id: project.id,
        deployment_id: deployment.id,
        job_id: failedJob?.job_id ?? '',
      },
    }),
    enabled: isFailed && !!failedJob,
  })
  const reportText = editedText ?? previewQuery.data?.redacted_log ?? ''

  const sendReport = useMutation({
    ...sendFailureReportMutation(),
    meta: {
      errorTitle: 'Failed to send failure report',
    },
    onSuccess: () => {
      toast.success('Failure report sent — thank you for helping us fix this')
      setIsDialogOpen(false)
      setEditedText(null)
    },
  })

  if (!isFailed || !failedJob) return null

  const handleOpenGithubIssue = async () => {
    const body = previewQuery.data?.github_issue_body ?? ''
    const title = previewQuery.data?.github_issue_title ?? 'Deploy failure'
    if (previewQuery.data?.redacted_log) {
      await writeToClipboard(previewQuery.data.redacted_log)
      toast.info('Redacted log copied — paste it into the issue body')
    }
    const url = `https://github.com/gotempsh/temps/issues/new?title=${encodeURIComponent(
      title
    )}&body=${encodeURIComponent(body)}`
    window.open(url, '_blank', 'noopener,noreferrer')
  }

  return (
    <Card>
      <CardContent className="flex flex-col gap-3 p-4 sm:flex-row sm:items-center sm:justify-between">
        <div className="min-w-0">
          <p className="text-sm font-medium">
            Help us fix this in the next release
          </p>
          <p className="mt-0.5 text-sm text-muted-foreground">
            Send a redacted copy of the failure trace to the Temps team, or open
            a GitHub issue.
          </p>
        </div>
        <div className="flex flex-col gap-2 sm:flex-row">
          <Dialog open={isDialogOpen} onOpenChange={setIsDialogOpen}>
            <TooltipProvider>
              <Tooltip>
                <TooltipTrigger asChild>
                  <span>
                    <DialogTrigger asChild>
                      <Button
                        size="sm"
                        disabled={
                          previewQuery.data?.reporting_enabled === false
                        }
                      >
                        <Send className="mr-2 h-4 w-4" />
                        Send failure report
                      </Button>
                    </DialogTrigger>
                  </span>
                </TooltipTrigger>
                {previewQuery.data?.reporting_enabled === false && (
                  <TooltipContent>
                    This server does not send reports: it is private (Settings
                    &gt; Outgoing connections) or was started with
                    TEMPS_TELEMETRY off.
                  </TooltipContent>
                )}
              </Tooltip>
            </TooltipProvider>
            <DialogContent className="max-h-[90dvh] max-w-2xl overflow-y-auto">
              <DialogHeader>
                <DialogTitle>Send failure report</DialogTitle>
                <DialogDescription>
                  This is a redacted copy of the build trace for the failed
                  stage. Review and edit it before sending — nothing is sent
                  until you press Send.
                </DialogDescription>
              </DialogHeader>
              {previewQuery.isLoading ? (
                <Skeleton className="h-64 w-full" />
              ) : (
                <Textarea
                  aria-label="Failure report"
                  value={reportText}
                  onChange={(e) => setEditedText(e.target.value)}
                  className="h-64 font-mono text-xs"
                />
              )}
              <DialogFooter>
                <Button
                  onClick={() =>
                    sendReport.mutate({
                      path: {
                        project_id: project.id,
                        deployment_id: deployment.id,
                        job_id: failedJob.job_id,
                      },
                      body: { report_text: reportText },
                    })
                  }
                  disabled={sendReport.isPending || !reportText}
                >
                  {sendReport.isPending ? 'Sending...' : 'Send'}
                </Button>
              </DialogFooter>
            </DialogContent>
          </Dialog>
          <Button variant="outline" size="sm" onClick={handleOpenGithubIssue}>
            <GithubIcon className="mr-2 h-4 w-4" />
            Open a GitHub issue instead
          </Button>
        </div>
      </CardContent>
    </Card>
  )
}

function urlEntryLabel(entry: UrlEntry): string {
  const service = entry.service
    ? `${entry.service.name}:${entry.service.port}`
    : null
  if (entry.kind === 'primary')
    return service ? `Primary · ${service}` : 'Primary'
  return service ?? 'Preview'
}

// A screenshot rendered inside browser chrome, with the live URL in the address
// bar. The screenshot always opens the environment URL it was taken of. When
// the deployment is reachable at several URLs (custom domains, extra public
// Compose ports), the address bar becomes a picker; open and copy follow the
// selected URL.
function BrowserFrameScreenshot({
  deployment,
  project,
  url,
  entries,
  screenshotsEnabled,
}: {
  deployment: DeploymentResponse
  project: ProjectResponse
  url: string | null
  entries: UrlEntry[]
  screenshotsEnabled: boolean
}) {
  const [selectedUrl, setSelectedUrl] = useState<string | null>(null)
  const selected =
    entries.find((entry) => entry.url === selectedUrl) ?? entries[0] ?? null
  const activeUrl = selected?.url ?? url
  const location = deployment.screenshot_location
  const display = activeUrl
    ? displayUrl(activeUrl)
    : deployment.environment.name
  const showsOtherUrl = Boolean(url && activeUrl && activeUrl !== url)
  const generating =
    !location &&
    screenshotsEnabled &&
    (deployment.status === 'completed' || deployment.status === 'running')

  // Only render a preview body when there's something to show — a screenshot,
  // or a short "generating" strip. With no screenshot, the frame collapses to
  // just the address bar rather than a large empty box.
  let body: ReactNode = null
  if (location) {
    body = (
      <ReloadableImage
        src={screenshotSrc(location)}
        alt={`${project.name} deployment ${deployment.id}`}
        className="block max-h-[420px] w-full bg-muted object-cover object-top"
      />
    )
  } else if (generating) {
    body = (
      <div className="flex h-36 w-full flex-col items-center justify-center gap-2 bg-muted/30 text-muted-foreground">
        <Camera className="h-5 w-5" />
        <span className="text-sm">
          {deployment.status === 'completed'
            ? 'Generating preview screenshot…'
            : 'Deployment in progress…'}
        </span>
      </div>
    )
  }

  return (
    <Card className="overflow-hidden">
      <div className="flex items-center gap-2 bg-muted/40 px-3 py-2">
        <div className="hidden shrink-0 items-center gap-1.5 sm:flex">
          <span className="h-2.5 w-2.5 rounded-full bg-foreground/20" />
          <span className="h-2.5 w-2.5 rounded-full bg-foreground/20" />
          <span className="h-2.5 w-2.5 rounded-full bg-foreground/20" />
        </div>
        {activeUrl && entries.length > 1 ? (
          <>
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <button
                  type="button"
                  aria-label={`Deployment URL: ${display}. ${entries.length} URLs available`}
                  className="flex min-w-0 flex-1 items-center gap-2 rounded-md border border-gray-950/5 dark:border-white/5 bg-background px-2.5 py-1 text-left text-xs text-muted-foreground transition-colors hover:text-foreground"
                >
                  <Globe className="h-3.5 w-3.5 shrink-0" />
                  <span className="truncate">{display}</span>
                  {selected && (
                    <span className="shrink-0 rounded border border-gray-950/10 dark:border-white/10 px-1.5 font-mono text-[10px] leading-4 max-sm:hidden">
                      {urlEntryLabel(selected)}
                    </span>
                  )}
                  <span className="ml-auto flex shrink-0 items-center gap-1 pl-2">
                    <span className="tabular-nums">{entries.length} URLs</span>
                    <ChevronsUpDown className="h-3 w-3" />
                  </span>
                </button>
              </DropdownMenuTrigger>
              <DropdownMenuContent
                align="start"
                className="w-[var(--radix-dropdown-menu-trigger-width)] min-w-72"
              >
                {entries.map((entry) => (
                  <DropdownMenuItem
                    key={entry.url}
                    onSelect={() => setSelectedUrl(entry.url)}
                    className="gap-2 text-xs"
                  >
                    <Check
                      className={cn(
                        'h-3.5 w-3.5 shrink-0',
                        entry.url === activeUrl ? 'opacity-100' : 'opacity-0'
                      )}
                    />
                    <span className="truncate">{entry.display}</span>
                    <span className="ml-auto shrink-0 rounded border border-gray-950/10 dark:border-white/10 px-1.5 font-mono text-[10px] leading-4 text-muted-foreground">
                      {urlEntryLabel(entry)}
                    </span>
                  </DropdownMenuItem>
                ))}
              </DropdownMenuContent>
            </DropdownMenu>
            <a
              href={activeUrl}
              target="_blank"
              rel="noreferrer"
              aria-label={`Open ${display}`}
              title={`Open ${display}`}
              className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              <ExternalLink className="h-3.5 w-3.5" />
            </a>
          </>
        ) : activeUrl ? (
          <a
            href={activeUrl}
            target="_blank"
            rel="noreferrer"
            className="flex min-w-0 flex-1 items-center gap-2 rounded-md border border-gray-950/5 dark:border-white/5 bg-background px-2.5 py-1 text-xs text-muted-foreground transition-colors hover:text-foreground"
          >
            <Globe className="h-3.5 w-3.5 shrink-0" />
            <span className="truncate">{display}</span>
            <ExternalLink className="ml-auto h-3 w-3 shrink-0" />
          </a>
        ) : (
          <div className="flex min-w-0 flex-1 items-center gap-2 rounded-md border border-gray-950/5 dark:border-white/5 bg-background px-2.5 py-1 text-xs text-muted-foreground">
            <Globe className="h-3.5 w-3.5 shrink-0" />
            <span className="truncate">{display}</span>
          </div>
        )}
        {activeUrl && (
          <CopyButton
            value={activeUrl}
            minimal
            className="h-7 w-7 shrink-0 rounded-md text-muted-foreground hover:bg-accent hover:text-foreground"
          />
        )}
      </div>
      {body &&
        (url ? (
          <a
            href={url}
            target="_blank"
            rel="noreferrer"
            className="group relative block border-t border-gray-950/5 dark:border-white/5"
          >
            {body}
            {showsOtherUrl && url && (
              <span className="pointer-events-none absolute left-2 top-2 rounded bg-background/90 px-1.5 py-0.5 text-[11px] text-muted-foreground">
                Screenshot of {displayUrl(url)}
              </span>
            )}
            <span className="pointer-events-none absolute inset-0 bg-foreground/0 transition-colors group-hover:bg-foreground/5" />
          </a>
        ) : (
          <div className="border-t border-gray-950/5 dark:border-white/5">
            {body}
          </div>
        ))}
    </Card>
  )
}

// Unified deployment header: back link, status/environment badges, and the
// commit summary (hash + message + branch) all on a single row, with the
// primary + secondary actions on the right — above a single divider so the
// page's substantive content (preview, timings, config, stages) starts
// immediately after it.
function DeploymentHeader({
  project,
  deployment,
  isLive,
  primaryUrl,
  wasDeployed,
  commitUrls,
  buildStats,
  actions,
}: {
  project: ProjectResponse
  deployment: DeploymentResponse
  isLive: boolean
  primaryUrl: string | null
  wasDeployed: boolean
  commitUrls: CommitUrls
  buildStats: StatItem[]
  actions: OverviewActions
}) {
  const shortHash = deployment.commit_hash?.slice(0, 7)
  const firstLine = deployment.commit_message?.split('\n')[0]
  const hasCommit = Boolean(shortHash || firstLine || deployment.branch)
  const deploymentPath = {
    project_id: project.id,
    deployment_id: deployment.id,
  }
  return (
    <div className="flex flex-col gap-3 border-b border-gray-950/10 dark:border-white/10 pb-5 sm:flex-row sm:items-center sm:justify-between">
      <div className="flex min-w-0 flex-1 flex-wrap items-center gap-x-3 gap-y-2 sm:flex-nowrap">
        <Button
          variant="ghost"
          size="sm"
          asChild
          className="-ml-2 h-8 shrink-0 gap-1.5 px-2 text-muted-foreground"
        >
          <Link to={`/projects/${project.slug}/deployments`}>
            <ArrowLeft className="h-4 w-4" />
            Back
          </Link>
        </Button>
        <span
          className="hidden h-5 w-px shrink-0 bg-gray-950/10 dark:bg-white/10 sm:block"
          aria-hidden="true"
        />
        <div className="min-w-0 sm:shrink-0">
          <StatusBadges deployment={deployment} isLive={isLive} />
        </div>
        {hasCommit && (
          <>
            <span
              className="hidden h-5 w-px shrink-0 bg-gray-950/10 dark:bg-white/10 sm:block"
              aria-hidden="true"
            />
            <GitCommitHorizontal className="hidden h-4 w-4 shrink-0 text-muted-foreground sm:block" />
            {shortHash &&
              (commitUrls.commit ? (
                <a
                  href={commitUrls.commit}
                  target="_blank"
                  rel="noreferrer"
                  className="shrink-0 font-mono text-sm font-medium text-foreground hover:underline"
                >
                  {shortHash}
                </a>
              ) : (
                <span className="shrink-0 font-mono text-sm font-medium text-foreground">
                  {shortHash}
                </span>
              ))}
            {firstLine && (
              <span className="min-w-0 flex-1 truncate text-sm text-muted-foreground">
                {firstLine}
              </span>
            )}
            {deployment.branch && (
              <span className="inline-flex min-w-0 max-w-[160px] items-center gap-1 text-xs text-muted-foreground sm:max-w-none sm:shrink-0">
                <GitBranch className="h-3.5 w-3.5 shrink-0" />
                <span className="truncate">{deployment.branch}</span>
              </span>
            )}
          </>
        )}
        {buildStats.length > 0 && (
          <span className="ml-auto hidden shrink-0 items-center gap-2 pl-3 text-xs text-muted-foreground lg:flex">
            <Clock className="h-3.5 w-3.5" />
            {buildStats.map((stat, i) => (
              <span key={stat.label} className="inline-flex items-center gap-1">
                {i > 0 && <span className="text-muted-foreground">·</span>}
                <span>{stat.label}</span>
                <span className="font-medium tabular-nums text-foreground">
                  {stat.value}
                </span>
              </span>
            ))}
          </span>
        )}
      </div>
      <div className="flex shrink-0 items-center gap-2">
        <RefreshButton
          queryKeys={[
            getDeploymentQueryKey({ path: deploymentPath }),
            getDeploymentJobsQueryKey({ path: deploymentPath }),
          ]}
        />
        {wasDeployed && primaryUrl && <VisitButton url={primaryUrl} />}
        <SecondaryActions deployment={deployment} actions={actions} />
      </div>
    </div>
  )
}

// A screenshot-led hero where the live preview, the environment URL, and commit
// info are the focal point, stacked vertically.
function OverviewClassic(p: OverviewProps) {
  const { deployment, project, primaryUrl, urlEntries } = p
  // A failed/cancelled/in-progress deployment was never served, so its URL,
  // preview, and Visit affordances are meaningless — only show them once the
  // deployment has actually been deployed (completed, or completed-then-paused).
  const wasDeployed =
    deployment.status === 'completed' || deployment.status === 'paused'
  return (
    <div className="space-y-4">
      {wasDeployed && (
        <BrowserFrameScreenshot
          deployment={deployment}
          project={project}
          url={primaryUrl}
          entries={urlEntries}
          screenshotsEnabled={p.screenshotsEnabled}
        />
      )}
    </div>
  )
}

interface DeploymentDetailsProps {
  project: ProjectResponse
}
export function DeploymentDetails({ project }: DeploymentDetailsProps) {
  const { deploymentId } = useParams()
  const { setBreadcrumbs } = useBreadcrumbs()
  const [isRedeployModalOpen, setIsRedeployModalOpen] = useState(false)
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const {
    data: deployment,
    isLoading,
    error,
    refetch,
  } = useQuery({
    ...getDeploymentOptions({
      path: {
        project_id: project.id,
        deployment_id: Number(deploymentId) || 0,
      },
    }),
    enabled: !!project.slug && !!deploymentId,
    refetchInterval: (query) => {
      const data = query.state.data
      const status = data?.status
      // Auto-refresh if deployment is in a non-final state
      if (status === 'pending' || status === 'running') {
        return 5000 // Refresh every 5 seconds
      }
      // Also refresh if deployment is completed but screenshot is not yet available
      // (screenshot job runs after deployment is marked complete)
      if (status === 'completed' && !data?.screenshot_location) {
        return 3000 // Refresh every 3 seconds while waiting for screenshot
      }
      return false // Don't refresh for completed (with screenshot), failed, cancelled, or paused deployments
    },
  })

  // Whether the platform captures screenshots; off for roles that can't read it
  const screenshotsEnabled = useScreenshotsEnabled()

  const createDeployment = useMutation({
    ...triggerProjectPipelineMutation(),
    meta: {
      errorTitle: 'Failed to create deployment',
    },
    onSuccess: () => {
      setIsRedeployModalOpen(false)
      announceOperation(queryClient, 'Redeploy started')
    },
  })

  // Docker-image deployments re-pull the prebuilt image instead of invoking
  // the Git pipeline.
  const redeployImage = useMutation({
    ...deployFromImageMutation(),
    meta: {
      errorTitle: 'Failed to redeploy image',
    },
    onSuccess: () => {
      setIsRedeployModalOpen(false)
      announceOperation(queryClient, 'Redeploy started')
    },
  })

  const redeployStatic = useMutation({
    ...deployFromStaticMutation(),
    meta: {
      errorTitle: 'Failed to redeploy static files',
    },
    onSuccess: () => {
      setIsRedeployModalOpen(false)
      announceOperation(queryClient, 'Redeploy started')
    },
  })

  const deploymentSourceType = deployment
    ? resolveDeploymentSourceType(deployment, project.source_type)
    : undefined
  const redeployPlan = deployment
    ? deploymentRedeployPlan(deployment, project.source_type)
    : undefined

  const pauseDeployment = useMutation({
    ...pauseDeploymentMutation(),
    meta: {
      errorTitle: 'Failed to pause deployment',
    },
    onSuccess: () => {
      toast.success('Deployment paused successfully')
      refetch()
    },
  })

  const resumeDeployment = useMutation({
    ...resumeDeploymentMutation(),
    meta: {
      errorTitle: 'Failed to resume deployment',
    },
    onSuccess: () => {
      toast.success('Deployment resumed successfully')
      refetch()
    },
  })

  const cancelDeployment = useMutation({
    ...cancelDeploymentMutation(),
    meta: {
      errorTitle: 'Failed to cancel deployment',
    },
    onSuccess: () => {
      toast.success('Deployment cancelled successfully')
      refetch()
    },
  })

  const rollbackDeployment = useMutation({
    ...rollbackToDeploymentMutation(),
    meta: {
      errorTitle: 'Failed to rollback deployment',
    },
    onSuccess: () => {
      announceOperation(queryClient, 'Deployment rollback initiated')
      navigate(`/projects/${project.slug}/deployments?autoRefresh=true`)
    },
  })

  const handleRedeploy = async ({
    branch,
    commit,
    tag,
    environmentId,
    imageRef: editedImageRef,
    staticBundleId,
  }: {
    branch?: string
    commit?: string
    tag?: string
    environmentId: number
    imageRef?: string
    staticBundleId?: number
  }): Promise<boolean> => {
    if (!redeployPlan) {
      toast.error('This deployment is no longer available')
      return false
    }
    switch (redeployPlan.kind) {
      case 'docker_image': {
        const deploymentRuntime = historicalImageRuntime(deployment?.metadata)
        const ref =
          editedImageRef?.trim() || deployment?.metadata?.externalImageRef
        if (!ref) {
          toast.error('No image reference found for this deployment')
          return false
        }
        await redeployImage.mutateAsync({
          path: { project_id: project.id, environment_id: environmentId },
          body: {
            ...deploymentRuntime,
            image_ref: ref,
          },
        })
        navigate(`/projects/${project.slug}/deployments?autoRefresh=true`)
        return true
      }
      case 'static_files':
        if (!staticBundleId || staticBundleId !== redeployPlan.staticBundleId) {
          toast.error('The stored static bundle is no longer available')
          return false
        }
        await redeployStatic.mutateAsync({
          path: { project_id: project.id, environment_id: environmentId },
          body: {
            static_bundle_id: staticBundleId,
            health_check_path: deployment?.metadata?.healthCheckPath,
          },
        })
        navigate(`/projects/${project.slug}/deployments?autoRefresh=true`)
        return true
      case 'unsupported':
        toast.error(
          redeployPlan.sourceType === 'uploaded_source'
            ? 'Upload the source archive again to redeploy it'
            : 'This manual deployment has no reusable source artifact'
        )
        return false
      case 'git':
        await createDeployment.mutateAsync({
          path: {
            id: project.id,
          },
          body: {
            branch,
            commit,
            tag,
            environment_id: environmentId,
          },
        })
        navigate(`/projects/${project.slug}/deployments?autoRefresh=true`)
        return true
    }
  }

  const handlePauseDeployment = async () => {
    await pauseDeployment.mutateAsync({
      path: {
        project_id: project.id,
        deployment_id: Number(deploymentId),
      },
    })
  }

  const handleResumeDeployment = async () => {
    await resumeDeployment.mutateAsync({
      path: {
        project_id: project.id,
        deployment_id: Number(deploymentId),
      },
    })
  }

  const handleCancelDeployment = async () => {
    await cancelDeployment.mutateAsync({
      path: {
        project_id: project.id,
        deployment_id: Number(deploymentId),
      },
    })
  }

  const handleRollbackDeployment = async () => {
    await rollbackDeployment.mutateAsync({
      path: {
        project_id: project.id,
        deployment_id: Number(deploymentId),
      },
    })
  }

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Projects', href: '/projects' },
      { label: project.slug, href: `/projects/${project.slug}` },
      { label: 'Deployments', href: `/projects/${project.slug}/deployments` },
      { label: `Deployment ${deploymentId}` },
    ])
  }, [setBreadcrumbs, project.slug, deploymentId])

  // Declare what is on the page once, for "Hand off to agent" and the
  // built-in assistant alike. The details below go to the assistant only: the
  // handoff prompt carries the reference, never the record.
  usePageSubject(
    deployment
      ? {
          kind: 'deployment',
          project: { id: project.id, slug: project.slug, name: project.name },
          deploymentId: deployment.id,
        }
      : null,
    {
      assistantDetails: deployment
        ? [
            `Service: "${project.name}" (project slug: ${project.slug}, project id: ${project.id}).`,
            `Deployment #${deployment.id} — status: ${deployment.status ?? 'unknown'}${deployment.environment?.name ? `, environment: ${deployment.environment.name}` : ''}.`,
            deployment.branch ? `Branch: ${deployment.branch}.` : '',
            deployment.commit_hash
              ? `Commit: ${deployment.commit_hash.slice(0, 8)}${deployment.commit_message ? ` — ${deployment.commit_message.split('\n')[0]}` : ''}.`
              : '',
            deployment.cancelled_reason
              ? `Failure reason: ${deployment.cancelled_reason}.`
              : '',
            deployment.failure
              ? `Classified as ${deployment.failure.code} in the ${deployment.failure.stage} stage. Suggested fix: ${deployment.failure.remediation}`
              : '',
          ]
        : [],
    }
  )

  // Invalidate jobs query when deployment status changes to ensure fresh job data
  useEffect(() => {
    if (deployment) {
      queryClient.invalidateQueries({
        queryKey: [
          'get',
          '/projects/:project_id/deployments/:deployment_id/jobs',
          {
            path: {
              project_id: project.id,
              deployment_id: deployment.id,
            },
          },
        ],
      })
    }
  }, [deployment?.status, deployment?.id, deployment, project.id, queryClient])

  usePageTitle(`${project.slug} - Deployment ${deploymentId}`)

  if (error) {
    return (
      <div className="flex-1 overflow-auto">
        <div className="space-y-6 p-6">
          <div className="flex items-center gap-4">
            <Button variant="outline" size="sm" asChild>
              <Link to={`/projects/${project.slug}/deployments`}>
                <ArrowLeft className="mr-2 h-4 w-4" />
                Back to deployments
              </Link>
            </Button>
          </div>
          <ErrorAlert
            title="Failed to load deployment details"
            description={
              error instanceof Error
                ? error.message
                : 'An unexpected error occurred'
            }
            retry={() => refetch()}
          />
        </div>
      </div>
    )
  }

  if (isLoading) {
    return (
      <div className="flex-1 overflow-auto">
        <div className="space-y-6 p-6">
          <div className="flex items-center justify-between">
            <div className="flex items-center gap-4">
              <Button variant="outline" size="sm" asChild>
                <Link to={`/projects/${project.slug}/deployments`}>
                  <ArrowLeft className="mr-2 h-4 w-4" />
                  Back to deployments
                </Link>
              </Button>
              <Skeleton className="h-6 w-24" />
            </div>
            <div className="flex items-center gap-2">
              <Skeleton className="h-9 w-24" />
              <Skeleton className="h-9 w-24" />
              <Skeleton className="h-9 w-24" />
            </div>
          </div>

          <Card className="p-6">
            <div className="grid gap-6 md:grid-cols-2 lg:grid-cols-4">
              {Array.from({ length: 4 }).map((_, i) => (
                <div key={i} className="space-y-2">
                  <div className="flex items-center gap-2">
                    <Skeleton className="h-4 w-4" />
                    <Skeleton className="h-4 w-24" />
                  </div>
                  <Skeleton className="h-6 w-32" />
                </div>
              ))}
            </div>
          </Card>

          <Card>
            <div className="p-4">
              <div className="space-y-3">
                {Array.from({ length: 5 }).map((_, i) => (
                  <div key={i} className="flex items-start gap-2">
                    <Skeleton className="h-4 w-4 mt-1" />
                    <Skeleton className="h-4 w-full" />
                  </div>
                ))}
              </div>
            </div>
          </Card>
        </div>
      </div>
    )
  }

  if (!deployment) {
    return null
  }

  const md = deployment.metadata
  const cfg = deployment.deployment_config
  const primaryUrl = resolvePrimaryUrl(deployment)
  const urlEntries = buildUrlEntries(deployment, primaryUrl)
  const buildStats = buildSummaryStats(deployment)
  const isLive =
    deployment.status === 'pending' || deployment.status === 'running'

  const hasBuildConfig = Boolean(
    md &&
    (md.builder ||
      md.deploymentSourceType ||
      md.externalImageRef ||
      md.healthCheckPath ||
      md.dockerfilePath ||
      md.staticBundlePath ||
      md.imageUploadedLocally)
  )

  // The resource facts worth surfacing, as compact chips: CPU + memory
  // request/limit and replica count. Exposed port and feature toggles are omitted.
  const resourceBadges: string[] = []
  if (cfg?.cpuRequest != null) {
    const cpuLabel =
      cfg.cpuLimit != null && cfg.cpuLimit !== cfg.cpuRequest
        ? `${formatMicrocores(cfg.cpuRequest)}-${formatMicrocores(cfg.cpuLimit)} CPU`
        : `${formatMicrocores(cfg.cpuRequest)} CPU`
    resourceBadges.push(cpuLabel)
  }
  if (cfg?.memoryRequest != null) {
    const memoryLabel =
      cfg.memoryLimit != null && cfg.memoryLimit !== cfg.memoryRequest
        ? `${cfg.memoryRequest}-${cfg.memoryLimit} MB memory`
        : `${cfg.memoryRequest} MB memory`
    resourceBadges.push(memoryLabel)
  }
  if (cfg?.replicas != null)
    resourceBadges.push(
      `${cfg.replicas} replica${cfg.replicas === 1 ? '' : 's'}`
    )

  const overviewProps: OverviewProps = {
    project,
    deployment,
    primaryUrl,
    urlEntries,
    buildStats,
    isLive,
    screenshotsEnabled,
    commitUrls: commitWebUrls(project, deployment),
    actions: {
      onRedeploy: () => setIsRedeployModalOpen(true),
      onCancel: handleCancelDeployment,
      onPause: handlePauseDeployment,
      onResume: handleResumeDeployment,
      onRollback: handleRollbackDeployment,
      cancelPending: cancelDeployment.isPending,
      pausePending: pauseDeployment.isPending,
      resumePending: resumeDeployment.isPending,
      rollbackPending: rollbackDeployment.isPending,
    },
  }

  return (
    <div className="flex-1 overflow-auto">
      <div className="space-y-3 p-4 sm:p-6">
        {/* Unified header: back + status/env badges + commit + branch + timing,
            with actions on the right. */}
        <DeploymentHeader
          project={project}
          deployment={deployment}
          isLive={isLive}
          primaryUrl={primaryUrl}
          wasDeployed={
            deployment.status === 'completed' || deployment.status === 'paused'
          }
          commitUrls={overviewProps.commitUrls}
          buildStats={buildStats}
          actions={overviewProps.actions}
        />

        <DeployedImage deployment={deployment} />

        {/* Failure/cancellation reason — prominent, directly under the header. */}
        <CancelledReason
          deployment={deployment}
          projectSlug={project.slug}
          onRedeploySameSource={
            redeployPlan && canRedeploySameSource(deployment, redeployPlan)
              ? async () => {
                  const started = await handleRedeploy({
                    branch: deployment.branch || undefined,
                    commit: deployment.commit_hash || undefined,
                    tag: deployment.tag || undefined,
                    environmentId: deployment.environment_id,
                    staticBundleId:
                      redeployPlan.kind === 'static_files'
                        ? redeployPlan.staticBundleId
                        : undefined,
                  })
                  if (!started) {
                    throw new Error(
                      'The source of this deployment can no longer be redeployed'
                    )
                  }
                }
              : undefined
          }
          onEditImage={
            redeployPlan?.kind === 'docker_image'
              ? () => setIsRedeployModalOpen(true)
              : undefined
          }
        />

        {/* Failed Compose candidates are the primary debugging surface, so
            keep their live logs beside the concise failure summary instead
            of below the complete deployment pipeline. */}
        <RetainedFailedContainers
          projectId={deployment.project_id}
          projectSlug={project.slug}
          environmentId={deployment.environment_id}
          deploymentId={deployment.id}
          deploymentStatus={deployment.status}
          showLogsInitially={
            deployment.failure?.code === 'container_exited' ||
            deployment.failure?.code === 'out_of_memory'
          }
        />

        <DeployFailureReport project={project} deployment={deployment} />

        <ReachabilityWarningBanner
          warning={deployment.reachability_warning}
          projectId={project.id}
          projectSlug={project.slug}
        />

        {isComposeProject(project) && (
          <ComposeCheckAction
            projectId={deployment.project_id}
            deploymentId={deployment.id}
          />
        )}

        {resourceBadges.length > 0 && (
          <div className="flex flex-wrap items-center gap-2">
            {resourceBadges.map((badge) => (
              <Badge key={badge} variant="secondary">
                {badge}
              </Badge>
            ))}
          </div>
        )}

        {md?.isRollback && (
          <div className="flex items-center gap-2 rounded-md border border-gray-950/5 dark:border-white/5 bg-muted/40 px-3 py-2 text-sm">
            <RotateCcw className="h-4 w-4 shrink-0 text-muted-foreground" />
            <span className="text-muted-foreground">
              This is a rollback deployment
              {md.rolledBackFromId ? (
                <>
                  {' '}
                  restoring{' '}
                  <Link
                    to={`/projects/${project.slug}/deployments/${md.rolledBackFromId}`}
                    className="font-medium text-foreground hover:underline"
                  >
                    deployment #{md.rolledBackFromId}
                  </Link>
                </>
              ) : null}
              .
            </span>
          </div>
        )}

        {/* Deployment overview — preview and (extra) URLs. */}
        <OverviewClassic {...overviewProps} />

        {/* What it did to the project's metrics, once it served traffic. */}
        {servedTraffic(deployment) && (
          <DeploymentImpactCard project={project} deployment={deployment} />
        )}

        {/* Build configuration */}
        {hasBuildConfig && md && (
          <Card>
            <CardContent className="space-y-4 p-6">
              <h2 className="text-base font-semibold">Build configuration</h2>
              <dl className="grid grid-cols-1 gap-x-4 gap-y-4 sm:grid-cols-2">
                {md.builder && (
                  <Field
                    label="Builder"
                    value={<span className="capitalize">{md.builder}</span>}
                  />
                )}
                {md.deploymentSourceType && (
                  <div className="space-y-0.5">
                    <dt className="text-sm font-medium text-foreground">
                      Source type
                    </dt>
                    <dd>
                      <Badge variant="outline" className="capitalize">
                        {String(md.deploymentSourceType).replace('_', ' ')}
                      </Badge>
                    </dd>
                  </div>
                )}
                {md.dockerfilePath && (
                  <Field label="Dockerfile" value={md.dockerfilePath} mono />
                )}
                {md.healthCheckPath && (
                  <Field
                    label="Health check path"
                    value={md.healthCheckPath}
                    mono
                  />
                )}
                {md.staticBundlePath && (
                  <Field
                    label="Static bundle"
                    value={md.staticBundlePath}
                    mono
                  />
                )}
                {md.externalImageRef && (
                  <div className="space-y-0.5 sm:col-span-2">
                    <dt className="text-sm font-medium text-foreground">
                      Image
                    </dt>
                    <dd className="flex items-center gap-2">
                      <span className="truncate font-mono text-sm text-muted-foreground">
                        {md.externalImageRef}
                      </span>
                      <CopyButton
                        value={md.externalImageRef}
                        minimal
                        className="h-7 w-7 shrink-0 rounded-md text-muted-foreground hover:bg-accent hover:text-foreground"
                      />
                    </dd>
                  </div>
                )}
              </dl>
              {md.imageUploadedLocally && (
                <p className="text-sm text-muted-foreground">
                  Image was loaded locally and not pulled from a registry.
                </p>
              )}
            </CardContent>
          </Card>
        )}

        {/* Deployment Pipeline — failed stages expose a "Debug with AI" sidebar
          (ADR-023), gated by the user's project access */}
        <DeploymentStages project={project} deployment={deployment} />

        {/* Captured logs from previous containers (survive teardown) */}
        <DeploymentContainerLogs
          projectId={deployment.project_id}
          deploymentId={deployment.id}
        />

        <RedeploymentModal
          project={project}
          isOpen={isRedeployModalOpen}
          onClose={() => setIsRedeployModalOpen(false)}
          onConfirm={async (reference) => {
            await handleRedeploy(reference)
          }}
          mode="redeploy"
          defaultBranch={deployment.branch || ''}
          defaultCommit={deployment.commit_hash || ''}
          defaultTag={deployment.tag || ''}
          defaultType={
            deployment.tag ? 'tag' : deployment.branch ? 'branch' : 'commit'
          }
          defaultEnvironment={deployment.environment_id || 0}
          isLoading={
            createDeployment.isPending ||
            redeployImage.isPending ||
            redeployStatic.isPending
          }
          deploymentSourceType={deploymentSourceType}
          imageRef={deployment.metadata?.externalImageRef}
          staticBundleId={
            redeployPlan?.kind === 'static_files'
              ? redeployPlan.staticBundleId
              : undefined
          }
        />
      </div>
    </div>
  )
}
