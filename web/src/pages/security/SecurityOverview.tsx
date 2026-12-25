// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageHeader } from '@/components/layout/PageContainer'
import {
  getLatestScansPerEnvironmentOptions,
  getEnvironmentsOptions,
  triggerScanMutation,
  getProjectBySlugOptions,
  updateProjectSettingsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { ProjectResponse, ScanResponse } from '@/api/client'
import { VulnerabilityScanCard } from '@/components/vulnerabilities/VulnerabilityScanCard'
import { Card, CardContent } from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Progress } from '@/components/ui/progress'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import {
  Shield,
  AlertTriangle,
  CheckCircle2,
  Play,
  Loader2,
  Clock,
} from 'lucide-react'
import { useParams } from 'react-router'
import { toast } from 'sonner'
import { useEffect, type ReactNode } from 'react'
import { getErrorMessage } from '@/utils/errorHandling'
import {
  STALE_DATABASE_SHORT_LABEL,
  scanCompletedToast,
  scanFindingsTotal,
  staleDatabaseReason,
} from '@/lib/scan-verdict'

interface SecurityOverviewProps {
  project: ProjectResponse
}

function isScanInProgress(scan: ScanResponse | undefined): boolean {
  if (!scan) return false
  return scan.status === 'running' || scan.status === 'pending'
}

function getScanStatusBadge(scan: ScanResponse | undefined) {
  if (!scan) return null

  if (scan.status === 'running' || scan.status === 'pending') {
    return (
      <Badge
        variant="outline"
        className="bg-blue-500/10 text-blue-600 dark:text-blue-500 border-blue-500/20"
      >
        <Loader2 className="h-3 w-3 mr-1 animate-spin" />
        Scanning...
      </Badge>
    )
  }

  if (scan.status === 'failed') {
    return (
      <Badge
        variant="outline"
        className="bg-red-500/10 text-red-700 dark:text-red-500 border-red-500/20"
      >
        <AlertTriangle className="h-3 w-3 mr-1" />
        Failed
      </Badge>
    )
  }

  return null
}

/** A settled scan's verdict, as the badge beside its environment's name. */
/**
 * The tab of one environment: its name and the state of its latest scan. A
 * tab is never wider than the list, and a name too long for one line breaks,
 * so the badge beside it stays on the screen of a phone.
 */
export function EnvironmentScanTab({
  value,
  name,
  badge,
}: {
  value: string
  name: string
  badge: ReactNode
}) {
  return (
    <TabsTrigger
      value={value}
      className="max-w-full shrink whitespace-normal rounded-none border-b-2 border-transparent data-[state=active]:border-primary data-[state=active]:bg-transparent px-4 py-3"
    >
      <span className="flex min-w-0 items-center gap-2">
        <span className="min-w-0 text-left [overflow-wrap:anywhere]">
          {name}
        </span>
        {badge ? <span className="shrink-0">{badge}</span> : null}
      </span>
    </TabsTrigger>
  )
}

export function ScanSeverityBadge({ scan }: { scan: ScanResponse }) {
  const total = scanFindingsTotal(scan)
  const staleDatabase = staleDatabaseReason(scan)

  if (total === 0 && staleDatabase) {
    return (
      <Badge
        variant="outline"
        title={`Outdated database: ${staleDatabase}`}
        className="bg-amber-500/10 text-amber-700 dark:text-amber-400 border-amber-500/20"
      >
        <AlertTriangle className="h-3 w-3 mr-1" />
        {STALE_DATABASE_SHORT_LABEL}
        <span className="sr-only"> database</span>
      </Badge>
    )
  }

  if (total === 0) {
    return (
      <Badge
        variant="outline"
        className="bg-green-500/10 text-green-700 dark:text-green-500 border-green-500/20"
      >
        <CheckCircle2 className="h-3 w-3 mr-1" />
        Clean
      </Badge>
    )
  }

  if (scan.critical_count > 0) {
    return (
      <Badge
        variant="outline"
        className="bg-red-500/10 text-red-700 dark:text-red-500 border-red-500/20"
      >
        <AlertTriangle className="h-3 w-3 mr-1" />
        {scan.critical_count} Critical
      </Badge>
    )
  }

  if (scan.high_count > 0) {
    return (
      <Badge
        variant="outline"
        className="bg-orange-500/10 text-orange-700 dark:text-orange-500 border-orange-500/20"
      >
        <AlertTriangle className="h-3 w-3 mr-1" />
        {scan.high_count} High
      </Badge>
    )
  }

  return (
    <Badge
      variant="outline"
      className="bg-yellow-500/10 text-yellow-700 dark:text-yellow-500 border-yellow-500/20"
    >
      {total} Vulnerabilities
    </Badge>
  )
}

export function SecurityOverview({ project }: SecurityOverviewProps) {
  const { slug } = useParams<{ slug: string }>()
  const queryClient = useQueryClient()

  // Fetch environments
  const { data: environments, isLoading: isLoadingEnvironments } = useQuery({
    ...getEnvironmentsOptions({
      path: {
        project_id: project.id,
      },
    }),
  })

  // Fetch latest scans per environment with polling if any scan is in progress
  const { data: scans, isLoading: isLoadingScans } = useQuery({
    ...getLatestScansPerEnvironmentOptions({
      path: {
        project_id: project.id,
      },
    }),
    refetchInterval: (query) => {
      // Poll every 3 seconds if any scan is in progress
      const hasRunningScan = query.state.data?.some(isScanInProgress)
      return hasRunningScan ? 3000 : false
    },
  })

  // Show toast when scan completes
  useEffect(() => {
    if (!scans) return

    scans.forEach((scan) => {
      if (scan.status === 'completed' && scan.completed_at) {
        const completedAt = new Date(scan.completed_at)
        const now = new Date()
        const secondsSinceComplete =
          (now.getTime() - completedAt.getTime()) / 1000

        // Only show toast if scan completed in the last 10 seconds (recently completed)
        if (secondsSinceComplete < 10) {
          const { tone, title, description } = scanCompletedToast(scan)
          toast[tone](title, { description })
        }
      }
    })
  }, [scans])

  // Trigger scan mutation
  const triggerScan = useMutation({
    ...triggerScanMutation(),
    onSuccess: (data) => {
      toast.success('Vulnerability scan started', {
        description: `Scan #${data.scan_id} is now running. This may take a few minutes.`,
      })
      // Invalidate scans to refetch
      queryClient.invalidateQueries({
        queryKey: getLatestScansPerEnvironmentOptions({
          path: { project_id: project.id },
        }).queryKey,
      })
    },
    onError: (error) => {
      toast.error('Failed to start scan', {
        description: getErrorMessage(
          error,
          'An error occurred while starting the vulnerability scan'
        ),
      })
    },
  })

  const scanningEnabled = project.vulnerability_scanning_enabled ?? false

  const isLoading = isLoadingEnvironments || isLoadingScans

  if (isLoading) {
    return (
      <div className="space-y-6">
        <div className="space-y-2">
          <Skeleton className="h-8 w-64" />
          <Skeleton className="h-4 w-96" />
        </div>
        <Skeleton className="h-12 w-full" />
        <Skeleton className="h-64 w-full" />
      </div>
    )
  }

  // Create a map of environment ID to scan
  const scansByEnvironment = new Map<number, ScanResponse>()
  scans?.forEach((scan) => {
    if (scan.environment_id) {
      scansByEnvironment.set(scan.environment_id, scan)
    }
  })

  // No environments case
  if (!environments || environments.length === 0) {
    return (
      <div className="space-y-6">
        <SecurityScansHeader project={project} />
        {!scanningEnabled && <VulnerabilityScanningDisabledAlert />}
        <Card>
          <CardContent className="flex flex-col items-center justify-center py-12">
            <Shield className="h-12 w-12 text-muted-foreground mb-4" />
            <h3 className="text-lg font-medium mb-2">
              No environments configured
            </h3>
            <p className="text-muted-foreground text-center">
              Create an environment to start running vulnerability scans
            </p>
          </CardContent>
        </Card>
      </div>
    )
  }

  return (
    <div className="space-y-6">
      {/* Header */}
      <SecurityScansHeader project={project} />

      {!scanningEnabled && <VulnerabilityScanningDisabledAlert />}

      {/* Environment Tabs */}
      <Tabs defaultValue={environments[0]?.id.toString()} className="w-full">
        {/* A badge beside each name: the tabs wrap instead of scrolling. */}
        <TabsList className="w-full flex-wrap justify-start gap-y-0 overflow-x-visible border-b rounded-none h-auto p-0 bg-transparent">
          {environments.map((env) => {
            const scan = scansByEnvironment.get(env.id)
            const statusBadge = getScanStatusBadge(scan)
            const severityBadge =
              statusBadge || !scan ? null : <ScanSeverityBadge scan={scan} />

            return (
              <EnvironmentScanTab
                key={env.id}
                value={env.id.toString()}
                name={env.name}
                badge={statusBadge || severityBadge}
              />
            )
          })}
        </TabsList>

        {environments.map((env) => {
          const scan = scansByEnvironment.get(env.id)
          const isScanningThisEnv =
            triggerScan.isPending &&
            triggerScan.variables?.body?.environment_id === env.id

          return (
            <TabsContent
              key={env.id}
              value={env.id.toString()}
              className="mt-6"
            >
              {!scan ? (
                <Card>
                  <CardContent className="flex flex-col items-center justify-center py-12">
                    <Shield className="h-12 w-12 text-muted-foreground mb-4" />
                    <h3 className="text-lg font-medium mb-2">No scans yet</h3>
                    <p className="text-muted-foreground text-center mb-6">
                      Vulnerability scans will appear here after your first
                      deployment to{' '}
                      <span className="font-medium">{env.name}</span>
                    </p>
                    <TriggerScanButton
                      onClick={() => {
                        triggerScan.mutate({
                          path: { project_id: project.id },
                          body: { environment_id: env.id },
                        })
                      }}
                      disabled={triggerScan.isPending}
                      isPending={isScanningThisEnv}
                      scanningEnabled={scanningEnabled}
                    >
                      <Play className="h-4 w-4 mr-2" />
                      Create scan
                    </TriggerScanButton>
                  </CardContent>
                </Card>
              ) : (
                <div className="space-y-4">
                  {/* Show progress alert when scan is running */}
                  {isScanInProgress(scan) && (
                    <Alert className="border-blue-500/20 bg-blue-500/10">
                      <Clock className="h-4 w-4 text-blue-500" />
                      <AlertDescription className="text-blue-600 dark:text-blue-400">
                        <div className="flex items-center justify-between mb-2">
                          <span className="font-medium">
                            Scan #{scan.id} in progress...
                          </span>
                          <Loader2 className="h-4 w-4 animate-spin" />
                        </div>
                        <p className="text-sm text-muted-foreground mb-2">
                          This scan is currently running. Results will appear
                          automatically when complete.
                        </p>
                        <Progress value={undefined} className="h-1" />
                      </AlertDescription>
                    </Alert>
                  )}

                  <div className="flex justify-end">
                    <TriggerScanButton
                      onClick={() => {
                        triggerScan.mutate({
                          path: { project_id: project.id },
                          body: { environment_id: env.id },
                        })
                      }}
                      disabled={triggerScan.isPending || isScanInProgress(scan)}
                      isPending={isScanningThisEnv}
                      scanningEnabled={scanningEnabled}
                      variant="outline"
                    >
                      <Play className="h-4 w-4 mr-2" />
                      Run new scan
                    </TriggerScanButton>
                  </div>

                  {/* Only show scan card if scan is completed or failed */}
                  {!isScanInProgress(scan) && (
                    <div className="max-w-2xl">
                      <VulnerabilityScanCard
                        scan={scan}
                        projectSlug={slug || ''}
                        showEnvironment={false}
                      />
                    </div>
                  )}
                </div>
              )}
            </TabsContent>
          )
        })}
      </Tabs>
    </div>
  )
}

/**
 * Onboarding state for the disabled feature. Per the discoverability rules:
 * never render nothing — show what the feature would do, state precisely
 * what's off, and deep-link to the exact settings toggle that turns it on.
 */
function VulnerabilityScanningDisabledAlert() {
  return (
    <Alert className="border-amber-500/20 bg-amber-500/10">
      <Shield className="h-4 w-4 text-amber-700 dark:text-amber-400" />
      <AlertDescription className="text-amber-700 dark:text-amber-400">
        <div className="font-medium">
          Vulnerability scanning is off for this service
        </div>
        <p className="text-sm text-muted-foreground mt-1">
          Turn on the switch above to scan your deployed Docker images for known
          CVEs, categorized by severity, after every deploy and daily.
        </p>
      </AlertDescription>
    </Alert>
  )
}

/**
 * Page header with the opt-in switch beside it. Scanning is a single on/off
 * setting that takes effect immediately, so it lives where its results are
 * rather than behind a link to the security settings form.
 */
export function SecurityScansHeader({ project }: { project: ProjectResponse }) {
  const queryClient = useQueryClient()
  const enabled = project.vulnerability_scanning_enabled ?? false
  const update = useMutation({
    ...updateProjectSettingsMutation(),
    meta: { errorTitle: 'Failed to update vulnerability scanning' },
    onSuccess: () =>
      queryClient.invalidateQueries({
        queryKey: getProjectBySlugOptions({ path: { slug: project.slug } })
          .queryKey,
      }),
  })
  // Show the requested state while the change is saving.
  const checked = update.isPending
    ? (update.variables?.body?.vulnerability_scanning_enabled ?? enabled)
    : enabled
  return (
    <div className="flex flex-col gap-4 sm:flex-row sm:items-start sm:justify-between">
      <PageHeader
        title="Security scans"
        description="Known vulnerabilities in each environment's deployed image."
      />
      <div className="flex shrink-0 items-center gap-3">
        <Label htmlFor="vulnerability-scanning" className="text-sm">
          Scan after every deploy and daily
        </Label>
        <Switch
          id="vulnerability-scanning"
          checked={checked}
          disabled={update.isPending}
          onCheckedChange={(value) =>
            update.mutate({
              path: { project_id: project.id },
              body: { vulnerability_scanning_enabled: value },
            })
          }
        />
      </div>
    </div>
  )
}

interface TriggerScanButtonProps {
  onClick: () => void
  disabled: boolean
  isPending: boolean
  scanningEnabled: boolean
  variant?: 'default' | 'outline'
  children: ReactNode
}

/**
 * "Trigger scan" button, gated by the project's opt-in toggle. When scanning
 * is disabled the button stays disabled with a tooltip pointing at the exact
 * settings toggle, rather than either disappearing or letting the click hang
 * on a 409 the user has no way to explain.
 */
function TriggerScanButton({
  onClick,
  disabled,
  isPending,
  scanningEnabled,
  variant,
  children,
}: TriggerScanButtonProps) {
  const button = (
    <Button
      onClick={onClick}
      disabled={disabled || !scanningEnabled}
      variant={variant}
    >
      {isPending ? (
        <>
          <Loader2 className="h-4 w-4 mr-2 animate-spin" />
          Starting Scan...
        </>
      ) : (
        children
      )}
    </Button>
  )

  if (scanningEnabled) {
    return button
  }

  return (
    <TooltipProvider>
      <Tooltip>
        <TooltipTrigger asChild>
          {/* Wrap in a span: a disabled button doesn't fire hover/focus
              events, which would otherwise make the tooltip unreachable. */}
          <span tabIndex={0}>{button}</span>
        </TooltipTrigger>
        <TooltipContent>
          <p>
            Vulnerability scanning is off. Turn on the switch at the top of this
            page.
          </p>
        </TooltipContent>
      </Tooltip>
    </TooltipProvider>
  )
}
