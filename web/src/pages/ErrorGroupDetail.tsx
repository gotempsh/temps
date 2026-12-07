// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { PageTitle } from '@temps-sdk/ds'
import { HighlightedCode } from '@/components/ui/code-block'
import { FixErrorWithAgentButton } from '@/components/ai/FixErrorWithAgentButton'

import { ErrorEventResponse, ProjectResponse } from '@/api/client'
import {
  getEnvironmentsOptions,
  getErrorGroupOptions,
  getErrorGroupQueryKey,
  listErrorEventsOptions,
  listErrorEventsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { offersCrashFix } from '@/components/autofix/autofix-incident'
import { AutofixIncidentCard } from '@/components/autofix/AutofixIncidentCard'
import { SentryEventDetail } from '@/components/error-tracking/SentryEventDetail'
import { SentryListItem } from '@/components/error-tracking/SentryListItem'
import {
  listErrorGroupActivityQueryKey,
  updateErrorGroupMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { GroupMergeActions } from '@/components/error-tracking/GroupMergeActions'
import { IgnoreMenu } from '@/components/error-tracking/IgnoreMenu'
import { ResolveMenu } from '@/components/error-tracking/ResolveMenu'
import {
  resolveReleaseFields,
  type ResolveTarget,
} from '@/components/error-tracking/resolve-target'
import { AssigneeMenu } from '@/components/error-tracking/AssigneeMenu'
import { GroupActivity } from '@/components/error-tracking/GroupActivity'
import { GroupIssues } from '@/components/error-tracking/GroupIssues'
import { SuspectCommits } from '@/components/error-tracking/SuspectCommits'
import { PerformanceIssueCard } from '@/components/error-tracking/PerformanceIssueCard'
import { performanceEvidence } from '@/components/error-tracking/performance-evidence'
import {
  IGNORE_PRESETS,
  describeIgnoreState,
  ignorePresetConditions,
  type IgnoreConditions,
} from '@/components/error-tracking/ignore-presets'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { RefreshButton } from '@/components/ui/refresh-button'
import { queryKeyPrefix } from '@/lib/refresh'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { ScrollArea } from '@/components/ui/scroll-area'
import { Skeleton } from '@/components/ui/skeleton'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { usePageSubject } from '@/components/agent-handoff/page-subject'
import { useAuth } from '@/contexts/AuthContext'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { ShortId, groupTitle } from '@/components/error-tracking/ShortId'
import { EventAttachments } from '@/components/error-tracking/EventAttachments'
import { autoResolvedLine } from '@/components/error-tracking/auto-resolve'
import { cn } from '@/lib/utils'
import { extractSentryEvent } from '@/lib/sentry-utils'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { format } from 'date-fns'
import {
  AlertCircle,
  AlertTriangle,
  ArrowLeft,
  Check,
  EyeOff,
  Home,
  List,
  MessageSquare,
  MoreVertical,
  RotateCcw,
} from 'lucide-react'
import { useEffect, useState } from 'react'
import { useNavigate, useParams } from 'react-router'

export function ErrorGroupDetail({ project }: { project: ProjectResponse }) {
  const { projectSlug, errorGroupId } = useParams<{
    projectSlug: string
    errorGroupId: string
  }>()
  const navigate = useNavigate()
  const { setBreadcrumbs } = useBreadcrumbs()
  const queryClient = useQueryClient()
  const [selectedTab, setSelectedTab] = useState('overview')

  // Fetch error group details
  const {
    data: errorGroup,
    isLoading: isLoadingGroup,
    error: errorGroupError,
    refetch: refetchErrorGroup,
  } = useQuery({
    ...getErrorGroupOptions({
      path: { group_id: parseInt(errorGroupId!), project_id: project.id },
    }),
    enabled: !!errorGroupId,
  })

  // Fetch error events for this group
  const { data: errorEvents, isLoading: isLoadingEvents } = useQuery({
    ...listErrorEventsOptions({
      path: { group_id: parseInt(errorGroupId!), project_id: project.id },
      query: {
        page_size: 100,
        page: 1,
      },
    }),
    enabled: !!errorGroupId,
  })

  const statusMutation = useMutation({
    ...updateErrorGroupMutation(),
    meta: { errorTitle: 'Failed to update error status' },
    onSuccess: () => {
      queryClient.invalidateQueries({
        queryKey: getErrorGroupOptions({
          path: { group_id: parseInt(errorGroupId!), project_id: project.id },
        }).queryKey,
      })
      queryClient.invalidateQueries({
        queryKey: queryKeyPrefix(listErrorGroupActivityQueryKey, {
          path: { group_id: parseInt(errorGroupId!), project_id: project.id },
        }),
      })
    },
  })

  const updateStatus = (
    status: string,
    ignore?: IgnoreConditions,
    resolveTarget: ResolveTarget = { kind: 'now' }
  ) => {
    statusMutation.mutate({
      path: { group_id: parseInt(errorGroupId!), project_id: project.id },
      body: { status, ignore, ...resolveReleaseFields(resolveTarget) },
    })
  }

  const { user: currentUser } = useAuth()

  const { data: environments } = useQuery({
    ...getEnvironmentsOptions({ path: { project_id: project.id } }),
  })

  usePageTitle(errorGroup ? groupTitle(errorGroup, 'Error') : 'Error Details')

  useEffect(() => {
    if (errorGroup && projectSlug) {
      setBreadcrumbs([
        { label: 'Projects', href: '/projects' },
        { label: projectSlug, href: `/projects/${projectSlug}` },
        { label: 'Error tracking', href: `/projects/${projectSlug}/errors` },
        { label: errorGroup.short_id || errorGroup.title || 'Error Details' },
      ])
    }
  }, [setBreadcrumbs, errorGroup, projectSlug])

  // Declare what is on the page once, for "Hand off to agent" and the
  // built-in assistant alike. The ID is the loaded group's, not the
  // address's: `parseInt` and `Number` read a link like `2e2` differently.
  usePageSubject(
    errorGroup && Number.isSafeInteger(errorGroup.id) && errorGroup.id > 0
      ? {
          kind: 'error_group',
          project: { id: project.id, slug: project.slug, name: project.name },
          groupId: errorGroup.id,
        }
      : null,
    {
      assistantDetails: errorGroup
        ? [
            `Title: "${errorGroup.title}" (type: ${errorGroup.error_type ?? 'unknown'}).`,
            `Seen ${errorGroup.total_count} time(s); first ${errorGroup.first_seen}, last ${errorGroup.last_seen}.`,
          ]
        : [],
    }
  )

  const getSeverityColor = (level: string) => {
    switch (level?.toLowerCase()) {
      case 'error':
      case 'fatal':
        return 'text-red-700 dark:text-red-600 bg-red-100 dark:bg-red-900/20'
      case 'warning':
        return 'text-yellow-700 dark:text-yellow-600 bg-yellow-100 dark:bg-yellow-900/20'
      case 'info':
        return 'text-blue-600 bg-blue-100 dark:bg-blue-900/20'
      default:
        return 'text-gray-600 bg-gray-100 dark:bg-gray-900/20'
    }
  }

  if (isLoadingGroup || isLoadingEvents) {
    return (
      <div className="space-y-6">
        <div className="flex items-center justify-between">
          <Skeleton className="h-8 w-64" />
          <div className="flex gap-2">
            <Skeleton className="h-10 w-24" />
            <Skeleton className="h-10 w-24" />
          </div>
        </div>
        <Card>
          <CardHeader>
            <Skeleton className="h-6 w-32" />
            <Skeleton className="h-4 w-48" />
          </CardHeader>
          <CardContent>
            <div className="space-y-4">
              <Skeleton className="h-20" />
              <Skeleton className="h-20" />
              <Skeleton className="h-20" />
            </div>
          </CardContent>
        </Card>
      </div>
    )
  }

  const isNotFound =
    (errorGroupError as any)?.status === 404 ||
    (errorGroupError as any)?.title === 'Not Found'

  if (!errorGroup && errorGroupError && !isNotFound) {
    return (
      <div className="flex flex-col items-center justify-center gap-4 min-h-[400px]">
        <AlertCircle className="h-8 w-8 text-destructive" />
        <div className="text-center">
          <h2 className="text-lg font-semibold">Failed to load error group</h2>
          <p className="mt-1 text-sm text-muted-foreground">
            {errorGroupError instanceof Error
              ? errorGroupError.message
              : 'An unexpected error occurred. Please try again.'}
          </p>
        </div>
        <div className="flex gap-2">
          <Button variant="outline" onClick={() => void refetchErrorGroup()}>
            <RotateCcw className="mr-2 h-4 w-4" />
            Retry
          </Button>
          <Button
            variant="ghost"
            onClick={() => navigate(`/projects/${project.slug}/errors`)}
          >
            <ArrowLeft className="mr-2 h-4 w-4" />
            Back to error tracking
          </Button>
        </div>
      </div>
    )
  }

  if (!errorGroup) {
    return (
      <div className="flex items-center justify-center min-h-[400px]">
        <Alert>
          <AlertTriangle className="h-4 w-4" />
          <AlertDescription>Error group not found</AlertDescription>
        </Alert>
      </div>
    )
  }

  const groupPath = { group_id: errorGroup.id, project_id: project.id }
  const latestEvent = errorEvents?.data?.[0] as ErrorEventResponse | undefined
  const sentryEvent = latestEvent ? extractSentryEvent(latestEvent.data) : null
  const evidence =
    errorGroup?.issue_type === 'performance' && latestEvent
      ? performanceEvidence(latestEvent.data)
      : null

  return (
    <div>
      {/* Error Title Bar with Back Button */}
      <div className="mb-6 space-y-3">
        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="ghost"
            size="icon"
            onClick={() => navigate(`/projects/${project.slug}/errors`)}
            className="-ml-2 shrink-0"
            aria-label="Back to error tracking"
          >
            <ArrowLeft className="h-4 w-4" />
          </Button>
          <Badge
            className={cn(getSeverityColor(errorGroup.error_type || 'error'))}
          >
            {errorGroup.error_type || 'error'}
          </Badge>
          {(errorGroup as any).status &&
            (errorGroup as any).status !== 'unresolved' && (
              <Badge
                variant={
                  (errorGroup as any).status === 'resolved'
                    ? 'default'
                    : 'secondary'
                }
                className="text-xs"
              >
                {(errorGroup as any).status}
              </Badge>
            )}
          {errorGroup.short_id && <ShortId value={errorGroup.short_id} />}
          {errorGroup.environment_id != null && (
            <Badge variant="outline" className="capitalize text-xs">
              {environments?.find((e) => e.id === errorGroup.environment_id)
                ?.name ?? 'Unknown environment'}
            </Badge>
          )}
        </div>

        <PageTitle className="text-lg sm:text-xl md:text-2xl font-semibold break-words">
          {errorGroup.title}
        </PageTitle>

        <GroupMergeActions
          projectId={project.id}
          projectSlug={project.slug}
          groupId={errorGroup.id}
          mergedIntoGroupId={errorGroup.merged_into_group_id}
        />

        {errorGroup.ignore && (
          <p className="text-sm text-muted-foreground">
            {describeIgnoreState(
              errorGroup.ignore,
              errorGroup.total_count ?? 0
            )}
          </p>
        )}

        {errorGroup.resolution?.auto_resolved_after_hours != null && (
          <p className="text-sm text-muted-foreground">
            {autoResolvedLine(errorGroup.resolution.auto_resolved_after_hours)}
          </p>
        )}

        {errorGroup.resolution?.in_release && (
          <p className="text-sm text-muted-foreground">
            Resolved in {errorGroup.resolution.in_release}: events from it or a
            newer release reopen it; older releases keep it resolved.
          </p>
        )}

        {errorGroup.resolution?.in_next_release && (
          <p className="text-sm text-muted-foreground">
            {errorGroup.resolution.after_release
              ? `Resolved in the release after ${errorGroup.resolution.after_release}: events from that release or an older one keep it resolved, and the first event from a newer release reopens it.`
              : 'Resolved in the next release: the first event from a newer release reopens it.'}
          </p>
        )}

        {/* The actions stay one group: when they do not fit beside the
            details they move below them together. */}
        <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-3">
          <div className="flex min-w-0 flex-col gap-1 text-sm text-muted-foreground sm:flex-row sm:flex-wrap sm:items-center sm:gap-x-2 sm:gap-y-1">
            <span>{errorGroup.total_count || 0} occurrences</span>
            <span className="hidden sm:inline">•</span>
            <span>
              First seen <TimeAgo date={errorGroup.first_seen} />
            </span>
            <span className="hidden sm:inline">•</span>
            <span>
              Last seen <TimeAgo date={errorGroup.last_seen} />
            </span>
          </div>

          <div
            role="group"
            aria-label="Error actions"
            className="flex shrink-0 items-center gap-2"
          >
            <RefreshButton
              queryKeys={[
                getErrorGroupQueryKey({ path: groupPath }),
                queryKeyPrefix(listErrorEventsQueryKey, { path: groupPath }),
              ]}
            />
            {(errorGroup as any).status !== 'resolved' && (
              <FixErrorWithAgentButton
                error={{
                  id: errorGroup.id,
                  title: errorGroup.title,
                  error_type: errorGroup.error_type,
                  environment_name:
                    errorGroup.environment_id != null
                      ? environments?.find(
                          (e) => e.id === errorGroup.environment_id
                        )?.name
                      : undefined,
                  project: {
                    id: project.id,
                    slug: project.slug,
                    name: project.name,
                  },
                }}
              />
            )}
            <AssigneeMenu
              projectId={project.id}
              groupId={errorGroup.id}
              assignee={errorGroup.assignee}
              legacyAssignedTo={errorGroup.assigned_to}
              currentUserId={currentUser?.id}
            />

            {/* Desktop: full action buttons */}
            <div className="hidden items-center gap-2 sm:flex">
              {(errorGroup as any).status !== 'resolved' && (
                <ResolveMenu
                  onResolve={(target) =>
                    updateStatus('resolved', undefined, target)
                  }
                  disabled={statusMutation.isPending}
                  shortId={errorGroup.short_id}
                  repositorySetupHref={
                    project.git_provider_connection_id == null
                      ? `/projects/${project.slug}/settings/git`
                      : null
                  }
                />
              )}
              {(errorGroup as any).status !== 'resolved' && (
                <IgnoreMenu
                  onIgnore={(conditions) => updateStatus('ignored', conditions)}
                  disabled={statusMutation.isPending}
                />
              )}
              {((errorGroup as any).status === 'resolved' ||
                (errorGroup as any).status === 'ignored') && (
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => updateStatus('unresolved')}
                  disabled={statusMutation.isPending}
                >
                  <RotateCcw className="h-4 w-4 mr-1.5" />
                  Unresolve
                </Button>
              )}
            </div>

            {/* Mobile: actions collapsed behind a kebab menu */}
            <div className="sm:hidden">
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <Button
                    variant="outline"
                    size="icon"
                    disabled={statusMutation.isPending}
                    aria-label="Error actions"
                  >
                    <MoreVertical className="h-4 w-4" />
                  </Button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="end">
                  {(errorGroup as any).status !== 'resolved' && (
                    <DropdownMenuItem onClick={() => updateStatus('resolved')}>
                      <Check className="mr-2 h-4 w-4" />
                      Resolve
                    </DropdownMenuItem>
                  )}
                  {(errorGroup as any).status !== 'resolved' && (
                    <DropdownMenuItem
                      onClick={() =>
                        updateStatus('resolved', undefined, {
                          kind: 'next_release',
                        })
                      }
                    >
                      <Check className="mr-2 h-4 w-4" />
                      Resolve in next release
                    </DropdownMenuItem>
                  )}
                  {(errorGroup as any).status !== 'resolved' &&
                    IGNORE_PRESETS.map(({ preset, label }) => (
                      <DropdownMenuItem
                        key={preset}
                        onClick={() =>
                          updateStatus(
                            'ignored',
                            ignorePresetConditions(preset)
                          )
                        }
                      >
                        <EyeOff className="mr-2 h-4 w-4" />
                        Ignore {label.charAt(0).toLowerCase() + label.slice(1)}
                      </DropdownMenuItem>
                    ))}
                  {((errorGroup as any).status === 'resolved' ||
                    (errorGroup as any).status === 'ignored') && (
                    <DropdownMenuItem
                      onClick={() => updateStatus('unresolved')}
                    >
                      <RotateCcw className="mr-2 h-4 w-4" />
                      Unresolve
                    </DropdownMenuItem>
                  )}
                </DropdownMenuContent>
              </DropdownMenu>
            </div>
          </div>
        </div>
      </div>

      {/* Autofix (ADR-054), on crashes. When autofix cannot run the card
          says why and links to the setting that fixes it. A warning or a
          performance issue is no crash to fix. */}
      {offersCrashFix({
        issueType: errorGroup.issue_type,
        level: sentryEvent?.sentry?.level,
      }) && (
        <div className="mb-6">
          <AutofixIncidentCard
            projectId={project.id}
            errorGroupId={parseInt(errorGroupId!)}
          />
        </div>
      )}

      {evidence && errorGroup && (
        <div className="mb-6">
          <PerformanceIssueCard
            projectSlug={project.slug}
            title={errorGroup.error_type}
            evidence={evidence}
          />
        </div>
      )}

      {/* Tabs for different views */}
      <Tabs value={selectedTab} onValueChange={setSelectedTab}>
        <TabsList className="grid w-full max-w-[600px] grid-cols-3">
          <TabsTrigger value="overview" icon={Home}>
            Overview
          </TabsTrigger>
          <TabsTrigger
            value="events"
            icon={List}
            count={errorEvents?.data?.length || 0}
          >
            Events
          </TabsTrigger>
          <TabsTrigger value="activity" icon={MessageSquare}>
            Activity
          </TabsTrigger>
        </TabsList>

        {/* Overview Tab - Show Sentry Event Detail or Fallback */}
        <TabsContent value="overview" className="space-y-4 mt-6">
          {/* Issues and suspect commits (ADR 111, D5) */}
          <div className="grid gap-4 lg:grid-cols-2">
            <Card>
              <CardContent className="pt-6">
                <GroupIssues
                  projectId={project.id}
                  groupId={parseInt(errorGroupId!)}
                  groupTitle={errorGroup.title}
                />
              </CardContent>
            </Card>
            <Card>
              <CardContent className="pt-6">
                <SuspectCommits
                  projectId={project.id}
                  groupId={parseInt(errorGroupId!)}
                />
              </CardContent>
            </Card>
          </div>
          {latestEvent && (
            <Card>
              <CardContent className="pt-6">
                <EventAttachments
                  projectId={project.id}
                  groupId={latestEvent.error_group_id}
                  eventId={latestEvent.id}
                />
              </CardContent>
            </Card>
          )}
          {sentryEvent ? (
            <SentryEventDetail
              event={sentryEvent}
              showRawData={false}
              showHeader={false}
              projectSlug={project.slug}
              groupId={Number(errorGroupId)}
            />
          ) : latestEvent ? (
            <Card>
              <CardHeader>
                <CardTitle>Latest event</CardTitle>
                <CardDescription>
                  {format(new Date(latestEvent.timestamp), 'PPpp')}
                </CardDescription>
              </CardHeader>
              <CardContent>
                <ScrollArea className="h-[400px]">
                  <pre className="text-xs whitespace-pre-wrap break-all">
                    <HighlightedCode
                      code={(() => {
                        // Show only meaningful fields, not raw stream-json blobs
                        const summary: Record<string, unknown> = {
                          id: latestEvent.id,
                          timestamp: latestEvent.timestamp,
                        }
                        const d = latestEvent.data as
                          Record<string, unknown> | undefined
                        if (d && typeof d === 'object') {
                          for (const key of [
                            'message',
                            'request',
                            'user',
                            'tags',
                            'contexts',
                            'environment',
                            'release',
                          ]) {
                            if (key in d && d[key]) summary[key] = d[key]
                          }
                        }
                        return JSON.stringify(summary, null, 2)
                      })()}
                      language="json"
                    />
                  </pre>
                </ScrollArea>
              </CardContent>
            </Card>
          ) : (
            <Alert>
              <AlertDescription>No event data available</AlertDescription>
            </Alert>
          )}
        </TabsContent>

        {/* Events Tab */}
        <TabsContent value="events" className="mt-6">
          {/* The list scrolls with the page: a fixed-height Radix viewport
              lays its content out as a table that grows to the widest line,
              which clips the cards on a phone. */}
          <div className="min-w-0 space-y-3" data-testid="error-group-events">
            {errorEvents?.data?.map((event) => {
              const eventSentry = extractSentryEvent(event.data)
              return eventSentry ? (
                <SentryListItem
                  key={event.id}
                  event={eventSentry}
                  attachmentCount={event.attachment_count ?? 0}
                  onClick={() =>
                    navigate(
                      `/projects/${project.slug}/errors/${errorGroupId}/event/${event.id}`
                    )
                  }
                />
              ) : (
                <Card
                  key={event.id}
                  className="cursor-pointer hover:bg-accent/50 transition-colors"
                  onClick={() =>
                    navigate(
                      `/projects/${project.slug}/errors/${errorGroupId}/event/${event.id}`
                    )
                  }
                >
                  <CardContent className="p-4">
                    <div className="text-sm text-muted-foreground">
                      {format(new Date(event.timestamp), 'PPpp')}
                    </div>
                    <div className="text-xs text-muted-foreground mt-1">
                      Event ID: {event.id}
                    </div>
                  </CardContent>
                </Card>
              )
            })}
          </div>
        </TabsContent>

        {/* Activity Tab: comments and history */}
        <TabsContent value="activity" className="mt-6">
          <GroupActivity
            projectId={project.id}
            projectSlug={project.slug}
            groupId={parseInt(errorGroupId!)}
            currentUserId={currentUser?.id}
            canModerate={currentUser?.role === 'admin'}
          />
        </TabsContent>
      </Tabs>
    </div>
  )
}
