// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  createNotificationRouteMutation,
  getNotificationRouteOptions,
  listNotificationProvidersOptions,
  listNotificationRoutesQueryKey,
  updateNotificationRouteMutation,
} from '@/api/client/@tanstack/react-query.gen'
import {
  ROUTE_PROJECT_LIMIT_ERROR_ID,
  RouteFilterFields,
} from '@/components/monitoring/RouteFilterFields'
import { RouteTestButton } from '@/components/monitoring/RouteTestButton'
import type {
  NotificationProviderResponse,
  NotificationRouteProject,
} from '@/api/client/types.gen'
import {
  acceptRouteProjectEdits,
  applyDraftEdit,
  applyProviderToggles,
  applyRouteProjectEdits,
  applySourceToggles,
  configuredSlackChannel,
  MAX_ROUTE_PROJECT_ROWS,
  noRouteProjectEdits,
  recordProviderToggle,
  recordRouteProjectChange,
  recordSourceChange,
  routeFilterLifted,
  routeProjectConflicts,
  routeProjectFilter,
  routeProjectsEdited,
  routeProjectsLeftEmpty,
  type RouteProjectEdits,
  routeCreateBody,
  routeUpdateBody,
  severities,
  severityLabels,
  severityRangeLabel,
} from '@/components/monitoring/notificationRouteUtils'
import { Callout } from '@temps-sdk/ds'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Checkbox } from '@/components/ui/checkbox'
import { EmptyState } from '@/components/ui/empty-state'
import { ReadFailure } from '@/components/ui/read-failure'
import { isVerifiedNotFound } from '@/lib/read-failure'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { PageHeader } from '@/components/layout/PageContainer'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowLeft, BellRing, Route as RouteIcon } from 'lucide-react'
import { FormEvent, useEffect, useMemo, useState } from 'react'
import {
  useLocation,
  useNavigate,
  useParams,
  useSearchParams,
} from 'react-router'
import {
  locationPath,
  returnNavigation,
  safeReturnTo,
  withReturnTo,
} from '@/lib/safe-return-to'
import { toast } from 'sonner'
import { scrollToElementId } from '@/lib/scroll-to-element'

type RouteDraft = {
  name: string
  enabled: boolean
  min_severity: string
  max_severity: string
  provider_ids: number[]
  project_filter: boolean
  projects: NotificationRouteProject[]
  sources: string[]
}

// The user's own edits to one route: changed fields, and destinations,
// notification types and projects ticked (true) or unticked (false). Kept
// with the id of the route they were made on, so they never carry over to
// another route the page moves to, and with the `updated_at` of the route
// their changes were started on, or last confirmed on (`editedFrom`): a route
// saved by someone else since is a different one from the route their changes
// were made on.
type RouteDraftEdits = {
  routeId: number
  editedFrom?: string
  changes: Partial<
    Omit<RouteDraft, 'provider_ids' | 'projects' | 'project_filter' | 'sources'>
  >
  providerToggles: Record<number, boolean>
  sourceToggles: Record<string, boolean>
  projectEdits: RouteProjectEdits
}

const noRouteEdits = (routeId: number): RouteDraftEdits => ({
  routeId,
  changes: {},
  providerToggles: {},
  sourceToggles: {},
  projectEdits: noRouteProjectEdits(),
})

const routeEdited = (edits: RouteDraftEdits) =>
  Object.keys(edits.changes).length > 0 ||
  Object.keys(edits.providerToggles).length > 0 ||
  Object.keys(edits.sourceToggles).length > 0 ||
  routeProjectsEdited(edits.projectEdits)

type RouteFieldErrors = {
  name?: string
  providers?: string
}

// Ids of the elements focus can move to when a field is invalid.
const ROUTE_NAME_ID = 'route-name'
const ROUTE_NAME_ERROR_ID = 'route-name-error'
const ROUTE_PROVIDERS_ERROR_ID = 'route-providers-error'
const ROUTE_FIRST_PROVIDER_ID = 'route-provider-first'
const ROUTE_ADD_PROVIDER_ID = 'route-add-provider'
const ROUTE_PROVIDERS_FAILURE_ID = 'route-providers-failure'

const emptyDraft = (): RouteDraft => ({
  name: '',
  enabled: true,
  min_severity: 'debug',
  max_severity: 'emergency',
  provider_ids: [],
  project_filter: false,
  projects: [],
  sources: [],
})

export function NotificationRouteForm() {
  const { id } = useParams<{ id: string }>()
  const navigate = useNavigate()
  const location = useLocation()
  const [searchParams] = useSearchParams()
  // Set when a task sent the user here to add a route first.
  const returnTo = safeReturnTo(searchParams.get('returnTo'))
  const queryClient = useQueryClient()
  const { setBreadcrumbs } = useBreadcrumbs()
  const routeId = Number.parseInt(id || '0', 10)
  const isEditing = Boolean(id)

  usePageTitle(
    isEditing ? 'Edit notification route' : 'Create notification route'
  )

  const {
    data: providers,
    isLoading: providersLoading,
    isError: providersError,
    error: providersReadError,
    refetch: refetchProviders,
    isFetching: providersFetching,
  } = useQuery({
    ...listNotificationProvidersOptions({ query: { page_size: 100 } }),
  })
  const {
    data: route,
    isLoading: routeLoading,
    isError: routeError,
    error: routeReadError,
    refetch: refetchRoute,
    isFetching: routeFetching,
  } = useQuery({
    ...getNotificationRouteOptions({ path: { id: routeId } }),
    enabled: isEditing && Number.isInteger(routeId) && routeId > 0,
  })
  const [draftEdits, setDraftEdits] = useState<RouteDraftEdits>(() =>
    noRouteEdits(routeId)
  )
  const [fieldErrors, setFieldErrors] = useState<RouteFieldErrors>({})
  const editsOf = (edits: RouteDraftEdits): RouteDraftEdits =>
    edits.routeId === routeId ? edits : noRouteEdits(routeId)
  // Changes start on the route as the page shows it when the first one is
  // made. A later change keeps that start: while someone else's save is
  // unconfirmed, typing in another field must not confirm it. Only "Keep my
  // changes" moves it (`confirmEdits`), and discarding drops the changes.
  const editedOn = (
    previous: RouteDraftEdits,
    next: RouteDraftEdits
  ): RouteDraftEdits => ({
    ...next,
    editedFrom:
      routeEdited(previous) && previous.editedFrom !== undefined
        ? previous.editedFrom
        : route?.updated_at,
  })
  // Edits made on another route (the page moved from one route to the next)
  // do not apply to this one.
  const currentEdits = editsOf(draftEdits)
  const baseDraft = useMemo<RouteDraft>(
    () =>
      route
        ? {
            name: route.name,
            enabled: route.enabled,
            min_severity: route.min_severity,
            max_severity: route.max_severity,
            provider_ids: route.provider_ids,
            project_filter: route.project_filter,
            projects: route.projects,
            sources: route.sources,
          }
        : emptyDraft(),
    [route]
  )
  const draftProjects = applyRouteProjectEdits(
    baseDraft.projects,
    currentEdits.projectEdits
  )
  const draft: RouteDraft = {
    ...baseDraft,
    ...currentEdits.changes,
    provider_ids: applyProviderToggles(
      baseDraft.provider_ids,
      currentEdits.providerToggles
    ),
    projects: draftProjects,
    project_filter: routeProjectFilter(
      baseDraft.project_filter,
      currentEdits.projectEdits,
      draftProjects
    ),
    sources: applySourceToggles(baseDraft.sources, currentEdits.sourceToggles),
  }
  // The route also forwards projects this user cannot access: the server
  // refuses their save, so the form says so instead of offering one.
  const partial = Boolean(route?.has_hidden_projects)
  // Someone else saved the route after this user started changing the form.
  // Their changes are shown on top of the route as it is now; when that
  // would forward every project or every type where the saved route does
  // not, they are asked first, because they never saw that outcome.
  const stale =
    isEditing &&
    routeEdited(currentEdits) &&
    route !== undefined &&
    currentEdits.editedFrom !== route.updated_at
  const filterLifted = routeFilterLifted(stale, baseDraft, draft)
  // No project is left although the user never chose "All projects".
  const projectsLeftEmpty = routeProjectsLeftEmpty(baseDraft, draft)
  // Projects whose saved rows changed under the user's change where one names
  // the whole project and the other single environments: shown as the user
  // chose, and not saved until they confirm.
  const projectConflicts = routeProjectConflicts(
    baseDraft.projects,
    currentEdits.projectEdits
  )
  // Saving waits for "Keep my changes" or "Discard changes".
  const held = filterLifted || projectConflicts.length > 0
  // What the user is told above the form while their changes sit on a route
  // that is no longer the one they were made on.
  const heldNotice = [
    stale
      ? 'The form shows the route as it is saved now, with your changes on top.'
      : 'The form shows the projects it still has, with your changes on top.',
    ...(projectsLeftEmpty
      ? [
          'No project you kept is still on the route, so saving would forward every project, which the saved route does not.',
        ]
      : filterLifted
        ? [
            'Together they would forward every project or every notification type, which the saved route does not. Check the filters before you save.',
          ]
        : []),
    ...(projectConflicts.length > 0
      ? [
          `For ${
            projectConflicts.length === 1
              ? 'one project'
              : `${projectConflicts.length} projects`
          }, the saved route and your choice differ on forwarding the whole project or single environments. The form shows your choice.`,
        ]
      : []),
    ...(held ? [] : ['Check it before you save.']),
  ]
  // The user confirms the form as it shows their changes now.
  const confirmEdits = () =>
    setDraftEdits((current) => {
      const edits = editsOf(current)
      return {
        ...edits,
        editedFrom: route?.updated_at,
        projectEdits: acceptRouteProjectEdits(
          baseDraft.projects,
          edits.projectEdits
        ),
      }
    })
  const tooManyProjects = draft.projects.length > MAX_ROUTE_PROJECT_ROWS
  const setDraft = (update: (current: RouteDraft) => RouteDraft) => {
    setDraftEdits((current) => {
      const edits = editsOf(current)
      // Destinations, types and projects change only through their own ticks, below.
      const {
        provider_ids: _providerIds,
        projects: _projects,
        project_filter: _projectFilter,
        sources: _sources,
        ...changes
      } = applyDraftEdit(baseDraft, edits.changes, update)
      return editedOn(edits, { ...edits, changes })
    })
  }
  const changeSources = (next: string[]) => {
    setDraftEdits((current) => {
      const edits = editsOf(current)
      return editedOn(edits, {
        ...edits,
        sourceToggles: recordSourceChange(
          baseDraft.sources,
          edits.sourceToggles,
          applySourceToggles(baseDraft.sources, edits.sourceToggles),
          next
        ),
      })
    })
  }
  const changeProjects = (next: NotificationRouteProject[]) => {
    setDraftEdits((current) => {
      const edits = editsOf(current)
      return editedOn(edits, {
        ...edits,
        projectEdits: recordRouteProjectChange(
          baseDraft.projects,
          edits.projectEdits,
          applyRouteProjectEdits(baseDraft.projects, edits.projectEdits),
          next
        ),
      })
    })
  }

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      {
        label: 'Notification routes',
        href: '/settings/notifications?tab=routes',
      },
      { label: isEditing ? route?.name || 'Edit Route' : 'Create Route' },
    ])
  }, [isEditing, route?.name, setBreadcrumbs])

  const providerById = useMemo(
    () =>
      new Map(
        (providers || []).map((provider: NotificationProviderResponse) => [
          provider.id,
          provider,
        ])
      ),
    [providers]
  )

  const returnToRoutes = () =>
    returnTo
      ? navigate(returnTo, returnNavigation())
      : navigate('/settings/notifications?tab=routes')
  const onSaved = async (message: string) => {
    await queryClient.invalidateQueries({
      queryKey: listNotificationRoutesQueryKey(),
    })
    toast.success(message)
    returnToRoutes()
  }

  const createMutation = useMutation({
    ...createNotificationRouteMutation(),
    meta: { errorTitle: 'Failed to create notification route' },
    onSuccess: () => onSaved('Notification route created'),
  })
  const updateMutation = useMutation({
    ...updateNotificationRouteMutation(),
    meta: { errorTitle: 'Failed to update notification route' },
    onSuccess: () => onSaved('Notification route updated'),
    // A refused save may mean someone else saved the route meanwhile (409):
    // read it again, so the form shows it with this user's changes on top.
    // In `onSettled`, not `onError`: an `onError` here would replace the
    // app's own, which is what tells the user the save failed and why.
    onSettled: (_saved, error) => {
      if (error) void refetchRoute()
    },
  })

  const toggleProvider = (providerId: number, checked: boolean) => {
    setFieldErrors((current) => ({ ...current, providers: undefined }))
    setDraftEdits((current) => {
      const edits = editsOf(current)
      return editedOn(edits, {
        ...edits,
        providerToggles: recordProviderToggle(
          baseDraft.provider_ids,
          edits.providerToggles,
          providerId,
          checked
        ),
      })
    })
  }

  const save = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    if (partial || held) return
    if (tooManyProjects) {
      scrollToElementId(ROUTE_PROJECT_LIMIT_ERROR_ID)
      return
    }
    // Report every missing field at once, each next to its own control.
    const errors: RouteFieldErrors = {}
    if (!draft.name.trim()) {
      errors.name = 'Route name is required'
    }
    if (draft.provider_ids.length === 0) {
      errors.providers = 'Select at least one provider'
    }
    setFieldErrors(errors)
    if (errors.name || errors.providers) {
      // Destinations render above the name (`order-first`), so the first
      // invalid field on screen is the destinations list.
      // Which control stands for the destinations depends on whether the
      // providers loaded, so take the first one that is actually on the page.
      const candidates = errors.providers
        ? [
            ROUTE_FIRST_PROVIDER_ID,
            ROUTE_ADD_PROVIDER_ID,
            ROUTE_PROVIDERS_FAILURE_ID,
            ROUTE_NAME_ID,
          ]
        : [ROUTE_NAME_ID]
      candidates
        .map((id) => document.getElementById(id))
        .find((element) => element !== null)
        ?.focus()
      return
    }

    if (isEditing) {
      updateMutation.mutate({
        path: { id: routeId },
        // The body is what differs from the route the form shows the
        // changes on top of; the server refuses it when that route was saved
        // by someone else since.
        body: {
          ...routeUpdateBody(baseDraft, draft),
          expected_updated_at: route?.updated_at,
        },
      })
    } else {
      createMutation.mutate({ body: routeCreateBody(draft) })
    }
  }

  const isLoading = providersLoading || (isEditing && routeLoading)
  const isSaving = createMutation.isPending || updateMutation.isPending

  // "Not found" only for an id that can never exist or a verified 404. A
  // failed or refused read (5xx, network, 401/403) is reported as such.
  if (
    (routeError && isVerifiedNotFound(routeReadError)) ||
    (isEditing && (!Number.isInteger(routeId) || routeId <= 0))
  ) {
    return (
      <div className="w-full min-w-0 space-y-6">
        <EmptyState
          icon={RouteIcon}
          title="Notification route not found"
          description="The requested route may have been deleted or is no longer available."
          action={<Button onClick={returnToRoutes}>Back to routes</Button>}
        />
      </div>
    )
  }

  if (routeError && !route) {
    return (
      <div className="w-full min-w-0 space-y-4">
        <ReadFailure
          resource="Notification route"
          error={routeReadError}
          onRetry={() => refetchRoute()}
          retrying={routeFetching}
        />
        <Button variant="outline" onClick={returnToRoutes}>
          <ArrowLeft className="mr-2 h-4 w-4" />
          {returnTo ? 'Back' : 'Back to routes'}
        </Button>
      </div>
    )
  }

  return (
    <div className="flex-1 overflow-auto">
      <div className="w-full min-w-0 space-y-6">
        <div className="space-y-4">
          <Button variant="ghost" className="-ml-3" onClick={returnToRoutes}>
            <ArrowLeft className="mr-2 h-4 w-4" />
            {returnTo ? 'Back' : 'Back to routes'}
          </Button>
          <PageHeader
            title={
              isEditing
                ? 'Edit notification route'
                : 'Create notification route'
            }
            description="Match a severity range, and optionally projects and notification types, to one or more destinations."
            actions={
              isEditing && route ? (
                <RouteTestButton routeId={route.id} routeName={route.name} />
              ) : undefined
            }
          />
          {partial && (
            <Callout
              tone="warning"
              title={
                route?.project_filter
                  ? 'Only part of this route is shown'
                  : 'You cannot save this route'
              }
            >
              {route?.project_filter
                ? 'It also forwards projects you cannot access, so you cannot save it.'
                : 'It forwards every project, and your access is limited to some of them.'}
            </Callout>
          )}
          {(stale || held) && (
            <Callout
              tone="warning"
              title={
                stale
                  ? 'This route was changed while you were editing'
                  : 'The projects of this route changed while you were editing'
              }
            >
              <p>{heldNotice.join(' ')}</p>
              <div className="mt-3 flex flex-col gap-2 sm:flex-row">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  title="Save the route as the form shows it now"
                  onClick={confirmEdits}
                >
                  Keep my changes
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  title="Drop your changes and show the saved route"
                  onClick={() => setDraftEdits(noRouteEdits(routeId))}
                >
                  Discard changes
                </Button>
              </div>
            </Callout>
          )}
          {routeError && route && (
            <ReadFailure
              resource="Notification route"
              error={routeReadError}
              cached
              onRetry={() => refetchRoute()}
              retrying={routeFetching}
            />
          )}
        </div>

        <form onSubmit={save}>
          <div className="grid gap-6">
            <Card>
              <CardHeader>
                <CardTitle>Route configuration</CardTitle>
                <CardDescription>
                  Define when this route matches and where notifications go.
                </CardDescription>
              </CardHeader>
              <CardContent className="flex flex-col gap-6">
                <div className="space-y-2">
                  <Label htmlFor={ROUTE_NAME_ID}>Name</Label>
                  <Input
                    id={ROUTE_NAME_ID}
                    value={draft.name}
                    placeholder="Critical incidents"
                    disabled={isLoading}
                    aria-invalid={fieldErrors.name ? true : undefined}
                    aria-describedby={
                      fieldErrors.name ? ROUTE_NAME_ERROR_ID : undefined
                    }
                    onChange={(event) => {
                      setFieldErrors((current) => ({
                        ...current,
                        name: undefined,
                      }))
                      setDraft((current) => ({
                        ...current,
                        name: event.target.value,
                      }))
                    }}
                  />
                  {fieldErrors.name && (
                    <p
                      id={ROUTE_NAME_ERROR_ID}
                      className="text-sm font-medium text-destructive"
                    >
                      {fieldErrors.name}
                    </p>
                  )}
                </div>

                <div className="space-y-3">
                  <Label>Severity range</Label>
                  <div className="grid gap-3 sm:grid-cols-2">
                    <div className="space-y-1.5">
                      <p className="text-xs text-muted-foreground">From</p>
                      <Select
                        value={draft.min_severity}
                        disabled={isLoading}
                        onValueChange={(min_severity) =>
                          setDraft((current) => ({
                            ...current,
                            min_severity,
                            max_severity:
                              severities.indexOf(min_severity) >
                              severities.indexOf(current.max_severity)
                                ? min_severity
                                : current.max_severity,
                          }))
                        }
                      >
                        <SelectTrigger>
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          {severities.map((severity) => (
                            <SelectItem key={severity} value={severity}>
                              {severityLabels[severity]}
                            </SelectItem>
                          ))}
                        </SelectContent>
                      </Select>
                    </div>
                    <div className="space-y-1.5">
                      <p className="text-xs text-muted-foreground">Through</p>
                      <Select
                        value={draft.max_severity}
                        disabled={isLoading}
                        onValueChange={(max_severity) =>
                          setDraft((current) => ({
                            ...current,
                            min_severity:
                              severities.indexOf(max_severity) <
                              severities.indexOf(current.min_severity)
                                ? max_severity
                                : current.min_severity,
                            max_severity,
                          }))
                        }
                      >
                        <SelectTrigger>
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          {severities.map((severity) => (
                            <SelectItem key={severity} value={severity}>
                              {severityLabels[severity]}
                            </SelectItem>
                          ))}
                        </SelectContent>
                      </Select>
                    </div>
                  </div>
                  <Badge variant="secondary">
                    {severityRangeLabel(draft.min_severity, draft.max_severity)}
                  </Badge>
                </div>

                <RouteFilterFields
                  projects={draft.projects}
                  sources={draft.sources}
                  projectsDeleted={
                    draft.project_filter && draft.projects.length === 0
                  }
                  disabled={isLoading}
                  onProjectsChange={changeProjects}
                  onSourcesChange={changeSources}
                />

                <div className="order-first space-y-3">
                  <div>
                    <Label>Destinations</Label>
                    <p className="mt-1 text-sm text-muted-foreground">
                      Create one Slack provider per webhook-bound channel, then
                      select the channel destinations for this route.
                    </p>
                  </div>
                  {providersError && !providers ? (
                    <div id={ROUTE_PROVIDERS_FAILURE_ID} tabIndex={-1}>
                      <ReadFailure
                        resource="Notification providers"
                        error={providersReadError}
                        onRetry={() => refetchProviders()}
                        retrying={providersFetching}
                      />
                    </div>
                  ) : !providersLoading && providers?.length === 0 ? (
                    <div className="rounded-lg border border-dashed p-6 text-center">
                      <BellRing className="mx-auto mb-3 h-6 w-6 text-muted-foreground" />
                      <p className="font-medium">No providers available</p>
                      <p className="mt-1 text-sm text-muted-foreground">
                        Add a destination before creating a route.
                      </p>
                      <Button
                        id={ROUTE_ADD_PROVIDER_ID}
                        type="button"
                        variant="outline"
                        className="mt-4"
                        aria-describedby={
                          fieldErrors.providers
                            ? ROUTE_PROVIDERS_ERROR_ID
                            : undefined
                        }
                        onClick={() =>
                          navigate(
                            withReturnTo(
                              '/settings/notifications/new',
                              locationPath(location)
                            )
                          )
                        }
                      >
                        Add provider
                      </Button>
                    </div>
                  ) : (
                    <div className="grid gap-3 sm:grid-cols-2">
                      {providers?.map((provider, index) => {
                        const selected = draft.provider_ids.includes(
                          provider.id
                        )
                        const channel = configuredSlackChannel(provider)
                        return (
                          <label
                            key={provider.id}
                            className="flex cursor-pointer items-start gap-3 rounded-lg border p-4 transition-colors hover:bg-muted/40"
                          >
                            <Checkbox
                              id={
                                index === 0
                                  ? ROUTE_FIRST_PROVIDER_ID
                                  : undefined
                              }
                              className="mt-0.5"
                              checked={selected}
                              disabled={isLoading}
                              aria-invalid={
                                fieldErrors.providers ? true : undefined
                              }
                              aria-describedby={
                                fieldErrors.providers
                                  ? ROUTE_PROVIDERS_ERROR_ID
                                  : undefined
                              }
                              onCheckedChange={(checked) =>
                                toggleProvider(provider.id, checked === true)
                              }
                            />
                            <span className="min-w-0 flex-1">
                              <span className="block truncate text-sm font-medium">
                                {provider.name}
                              </span>
                              <span className="mt-1 block text-xs capitalize text-muted-foreground">
                                {provider.provider_type}
                                {channel ? ` · ${channel}` : ''}
                              </span>
                            </span>
                          </label>
                        )
                      })}
                    </div>
                  )}
                  {fieldErrors.providers && (
                    <p
                      id={ROUTE_PROVIDERS_ERROR_ID}
                      className="text-sm font-medium text-destructive"
                    >
                      {fieldErrors.providers}
                    </p>
                  )}
                </div>
              </CardContent>
            </Card>

            <div className="space-y-4">
              <Card>
                <CardHeader>
                  <CardTitle className="text-base">Delivery behavior</CardTitle>
                </CardHeader>
                <CardContent className="space-y-4">
                  <div className="flex items-center justify-between gap-4">
                    <div>
                      <Label htmlFor="route-enabled">Route enabled</Label>
                      <p className="mt-1 text-xs text-muted-foreground">
                        Disabled routes never deliver notifications.
                      </p>
                    </div>
                    <Switch
                      id="route-enabled"
                      checked={draft.enabled}
                      disabled={isLoading}
                      onCheckedChange={(enabled) =>
                        setDraft((current) => ({ ...current, enabled }))
                      }
                    />
                  </div>
                  <div className="rounded-lg bg-muted/50 p-4 text-sm text-muted-foreground">
                    Every matching route sends once to each selected provider.
                    For exclusive delivery, keep severity ranges non-overlapping
                    or narrow the all-severities Default route.
                  </div>
                  {draft.provider_ids.length > 0 && (
                    <div className="space-y-2">
                      <p className="text-xs font-medium uppercase tracking-wide text-muted-foreground">
                        Selected destinations
                      </p>
                      {draft.provider_ids.map((providerId) => (
                        <div key={providerId} className="text-sm">
                          {providerById.get(providerId)?.name ||
                            `Provider ${providerId}`}
                        </div>
                      ))}
                    </div>
                  )}
                </CardContent>
              </Card>

              <div className="flex justify-end gap-3">
                <Button
                  type="button"
                  variant="outline"
                  className="sm:min-w-28"
                  onClick={returnToRoutes}
                >
                  Cancel
                </Button>
                <Button
                  type="submit"
                  className="sm:min-w-36"
                  disabled={
                    isLoading || isSaving || partial || held || tooManyProjects
                  }
                >
                  {isSaving ? 'Saving…' : isEditing ? 'Save' : 'Create route'}
                </Button>
              </div>
            </div>
          </div>
        </form>
      </div>
    </div>
  )
}
