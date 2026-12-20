// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  createNotificationRouteMutation,
  getNotificationRouteOptions,
  listNotificationProvidersOptions,
  listNotificationRoutesQueryKey,
  updateNotificationRouteMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { RouteFilterFields } from '@/components/monitoring/RouteFilterFields'
import { RouteTestButton } from '@/components/monitoring/RouteTestButton'
import type {
  NotificationProviderResponse,
  NotificationRouteProject,
} from '@/api/client/types.gen'
import {
  applyDraftEdit,
  applyProviderToggles,
  applyRouteProjectEdits,
  configuredSlackChannel,
  noRouteProjectEdits,
  recordRouteProjectChange,
  routeProjectsEdited,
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

// The user's own edits to one route: changed fields, destinations ticked
// (true) or unticked (false), and projects ticked or unticked the same way.
// Kept with the id of the route they were made on, so they never carry over
// to another route the page moves to.
type RouteDraftEdits = {
  routeId: number
  changes: Partial<
    Omit<RouteDraft, 'provider_ids' | 'projects' | 'project_filter'>
  >
  providerToggles: Record<number, boolean>
  projectEdits: RouteProjectEdits
}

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
  const [draftEdits, setDraftEdits] = useState<RouteDraftEdits>({
    routeId,
    changes: {},
    providerToggles: {},
    projectEdits: noRouteProjectEdits(),
  })
  const [fieldErrors, setFieldErrors] = useState<RouteFieldErrors>({})
  const editsOf = (edits: RouteDraftEdits): RouteDraftEdits =>
    edits.routeId === routeId
      ? edits
      : {
          routeId,
          changes: {},
          providerToggles: {},
          projectEdits: noRouteProjectEdits(),
        }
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
    project_filter: routeProjectsEdited(currentEdits.projectEdits)
      ? draftProjects.length > 0
      : baseDraft.project_filter,
  }
  // The route also forwards projects this user cannot access: the server
  // refuses their save, so the form says so instead of offering one.
  const partial = Boolean(route?.has_hidden_projects)
  const setDraft = (update: (current: RouteDraft) => RouteDraft) => {
    setDraftEdits((current) => {
      const edits = editsOf(current)
      // Destinations and projects change only through their own ticks, below.
      const {
        provider_ids: _providerIds,
        projects: _projects,
        project_filter: _projectFilter,
        ...changes
      } = applyDraftEdit(baseDraft, edits.changes, update)
      return { ...edits, changes }
    })
  }
  const changeProjects = (next: NotificationRouteProject[]) => {
    setDraftEdits((current) => {
      const edits = editsOf(current)
      return {
        ...edits,
        projectEdits: recordRouteProjectChange(
          baseDraft.projects,
          edits.projectEdits,
          applyRouteProjectEdits(baseDraft.projects, edits.projectEdits),
          next
        ),
      }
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
  })

  const toggleProvider = (providerId: number, checked: boolean) => {
    setFieldErrors((current) => ({ ...current, providers: undefined }))
    setDraftEdits((current) => {
      const edits = editsOf(current)
      return {
        ...edits,
        providerToggles: { ...edits.providerToggles, [providerId]: checked },
      }
    })
  }

  const save = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    if (partial) return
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
        body: routeUpdateBody(baseDraft, draft),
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
            <Callout tone="warning" title="Only part of this route is shown">
              It also forwards projects you cannot access, so you cannot save
              it.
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
                  onSourcesChange={(sources) =>
                    setDraft((current) => ({ ...current, sources }))
                  }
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
                  disabled={isLoading || isSaving || partial}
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
