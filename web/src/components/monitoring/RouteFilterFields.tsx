// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getEnvironmentsOptions,
  getProjectsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  NotificationRouteProject,
  NotificationSource,
  ProjectResponse,
} from '@/api/client/types.gen'
import {
  MAX_ROUTE_PROJECT_ROWS,
  notificationSourceDescriptions,
  notificationSourceLabels,
  notificationSources,
  toggleRouteEnvironment,
  toggleRouteProject,
  toggleSource,
} from '@/components/monitoring/notificationRouteUtils'
import {
  ServiceIcon,
  type ServiceIconProps,
} from '@/components/project/ServiceIcon'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { Skeleton } from '@/components/ui/skeleton'
import { keepPreviousData, useQuery } from '@tanstack/react-query'
import { useState } from 'react'

// The projects endpoint pages at 100; a search narrows larger instances.
const PROJECT_PAGE_SIZE = 20

export const ROUTE_PROJECT_LIMIT_ERROR_ID = 'route-project-limit-error'

// What the picker says, next to the projects, when more are selected than a route may name.
export const routeProjectLimitMessage = (selected: number) =>
  `A route names at most ${MAX_ROUTE_PROJECT_ROWS} projects and single environments; ${selected} are selected. Remove ${selected - MAX_ROUTE_PROJECT_ROWS} to save.`

type RouteFilterFieldsProps = {
  projects: NotificationRouteProject[]
  sources: string[]
  // The route was narrowed to projects that have all been deleted since.
  projectsDeleted: boolean
  disabled: boolean
  onProjectsChange: (projects: NotificationRouteProject[]) => void
  onSourcesChange: (sources: string[]) => void
}

export function RouteFilterFields({
  projects,
  sources,
  projectsDeleted,
  disabled,
  onProjectsChange,
  onSourcesChange,
}: RouteFilterFieldsProps) {
  const [search, setSearch] = useState('')
  const [page, setPage] = useState(1)
  const projectList = useQuery({
    ...getProjectsOptions({
      query: {
        page,
        per_page: PROJECT_PAGE_SIZE,
        search: search.trim() || undefined,
      },
    }),
    // The page being left stays on screen until the next one arrives, so the
    // pagination and the search box under the user's hand do not go away.
    placeholderData: keepPreviousData,
  })
  const total = projectList.data?.total ?? 0
  // A later page that failed to load reports no total: the page number keeps
  // the pagination on screen, and with it the way back.
  const totalPages = Math.max(page, Math.ceil(total / PROJECT_PAGE_SIZE), 1)
  const listed = projectList.data?.projects ?? []
  const listedIds = new Set(listed.map((project) => project.id))
  const selectedIds = [...new Set(projects.map((row) => row.project_id))]
  // Selected projects the current search or page hides stay visible and
  // removable.
  const hiddenSelected = selectedIds.filter((id) => !listedIds.has(id))
  const searchable =
    search.trim() !== '' || total > PROJECT_PAGE_SIZE || page > 1

  return (
    <div className="space-y-6">
      <div className="space-y-3">
        <div>
          <Label>Projects</Label>
          <p className="mt-1 text-sm text-muted-foreground">
            {projectsDeleted
              ? 'No projects: this route forwards nothing.'
              : projects.length === 0
                ? 'All projects, and notifications that belong to none.'
                : 'Only the selected projects. Notifications that belong to no project skip this route.'}
          </p>
          {projects.length > MAX_ROUTE_PROJECT_ROWS && (
            <p
              id={ROUTE_PROJECT_LIMIT_ERROR_ID}
              className="mt-1 text-sm font-medium text-destructive"
            >
              {routeProjectLimitMessage(projects.length)}
            </p>
          )}
        </div>
        {projectsDeleted && (
          <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
            <p className="text-sm font-medium text-destructive">
              The projects of this route were deleted, so it forwards nothing.
              Select projects, or forward every project.
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={disabled}
              title="Forward notifications of every project"
              onClick={() => onProjectsChange([])}
            >
              All projects
            </Button>
          </div>
        )}
        {searchable && (
          <Input
            aria-label="Search projects"
            placeholder="Search projects"
            value={search}
            disabled={disabled}
            className="w-full sm:w-[320px]"
            onChange={(event) => {
              setSearch(event.target.value)
              setPage(1)
            }}
            // Enter in a text field submits the enclosing route form, which
            // would save the route for every project before one is picked.
            onKeyDown={(event) => {
              if (event.key === 'Enter') event.preventDefault()
            }}
          />
        )}
        {projectList.isError && !projectList.data ? (
          <ReadFailure
            resource="Projects"
            error={projectList.error}
            onRetry={() => projectList.refetch()}
            retrying={projectList.isFetching}
          />
        ) : projectList.isLoading ? (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
            <Skeleton className="h-14 w-full" />
            <Skeleton className="h-14 w-full" />
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
            {hiddenSelected.map((projectId) => (
              <ProjectFilterOption
                key={projectId}
                projectId={projectId}
                name={`Project ${projectId}`}
                icon={{ name: `Project ${projectId}` }}
                rows={projects}
                disabled={disabled}
                onChange={onProjectsChange}
              />
            ))}
            {listed.map((project: ProjectResponse) => (
              <ProjectFilterOption
                key={project.id}
                projectId={project.id}
                name={project.name}
                icon={project}
                rows={projects}
                disabled={disabled}
                onChange={onProjectsChange}
              />
            ))}
            {listed.length === 0 && hiddenSelected.length === 0 && (
              <p className="text-sm text-muted-foreground">
                {search.trim() ? 'No matching projects.' : 'No projects yet.'}
              </p>
            )}
          </div>
        )}
        {totalPages > 1 && (
          <ResponsivePagination
            page={page}
            pageSize={PROJECT_PAGE_SIZE}
            total={total}
            totalPages={totalPages}
            onPageChange={setPage}
          />
        )}
      </div>

      <div className="space-y-3">
        <div>
          <Label>Notification types</Label>
          <p className="mt-1 text-sm text-muted-foreground">
            {sources.length === 0
              ? 'All notification types.'
              : 'Only the selected types.'}
          </p>
        </div>
        <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
          {notificationSources.map((source: NotificationSource) => (
            <label
              key={source}
              className="flex cursor-pointer items-start gap-3 rounded-lg border p-4 transition-colors hover:bg-muted/40"
            >
              <Checkbox
                className="mt-0.5"
                checked={sources.includes(source)}
                disabled={disabled}
                onCheckedChange={(checked) =>
                  onSourcesChange(
                    toggleSource(sources, source, checked === true)
                  )
                }
              />
              <span className="min-w-0 flex-1">
                <span className="block text-sm font-medium">
                  {notificationSourceLabels[source]}
                </span>
                <span className="mt-1 block text-xs text-muted-foreground">
                  {notificationSourceDescriptions[source]}
                </span>
              </span>
            </label>
          ))}
        </div>
      </div>
    </div>
  )
}

type ProjectFilterOptionProps = {
  projectId: number
  name: string
  /**
   * What `ServiceIcon` shows. A selected project not on this page carries no
   * id: the caller may not be able to read it.
   */
  icon: ServiceIconProps['service']
  rows: NotificationRouteProject[]
  disabled: boolean
  onChange: (rows: NotificationRouteProject[]) => void
}

function ProjectFilterOption({
  projectId,
  name,
  icon,
  rows,
  disabled,
  onChange,
}: ProjectFilterOptionProps) {
  const selected = rows.some((row) => row.project_id === projectId)
  const environments = useQuery({
    ...getEnvironmentsOptions({ path: { project_id: projectId } }),
    enabled: selected,
  })
  const selectedEnvironments = new Set(
    rows
      .filter(
        (row) => row.project_id === projectId && row.environment_id != null
      )
      .map((row) => row.environment_id as number)
  )

  return (
    <div className="rounded-lg border p-4">
      <label className="flex cursor-pointer items-center gap-3">
        <Checkbox
          checked={selected}
          disabled={disabled}
          onCheckedChange={(checked) =>
            onChange(toggleRouteProject(rows, projectId, checked === true))
          }
        />
        <ServiceIcon service={icon} size="xs" />
        <span className="min-w-0 flex-1 truncate text-sm font-medium [overflow-wrap:anywhere]">
          {name}
        </span>
      </label>
      {selected && (
        <div className="mt-3 space-y-2 pl-7">
          <p className="text-xs text-muted-foreground">
            {selectedEnvironments.size === 0
              ? 'All environments'
              : `${selectedEnvironments.size} selected`}
          </p>
          {environments.isError && !environments.data ? (
            <ReadFailure
              resource="Environments"
              error={environments.error}
              onRetry={() => environments.refetch()}
              retrying={environments.isFetching}
            />
          ) : environments.isLoading ? (
            <Skeleton className="h-5 w-32" />
          ) : (
            environments.data?.map((environment) => (
              <label
                key={environment.id}
                className="flex cursor-pointer items-center gap-2 text-sm"
              >
                <Checkbox
                  checked={selectedEnvironments.has(environment.id)}
                  disabled={disabled}
                  onCheckedChange={(checked) =>
                    onChange(
                      toggleRouteEnvironment(
                        rows,
                        projectId,
                        environment.id,
                        checked === true
                      )
                    )
                  }
                />
                <span className="min-w-0 truncate">{environment.name}</span>
              </label>
            ))
          )}
        </div>
      )}
    </div>
  )
}
