// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ErrorImpact } from '@/components/errors/ErrorImpact'
import { useServiceGroup } from '@/components/project-groups/ServiceGroupControl'
import { groupHref, TERMS } from '@/lib/terminology'
import { RedirectWithQuery } from '@/components/routing/RedirectWithQuery'
import { resolveEnvironmentParam } from '@/lib/reachability-page'
import {
  getLastDeploymentOptions,
  getEnvironmentVariablesOptions,
  getEnvironmentsOptions,
  getProjectBySlugOptions,
  updateProjectSettingsMutation,
  deployFromImageMutation,
  triggerProjectPipelineMutation,
} from '@/api/client/@tanstack/react-query.gen'
import {
  MonitoringProjectOverview,
  MonitoringProjectHeader,
} from '@/components/project/MonitoringProjectOverview'
import { AddProjectHosting } from '@/components/project/AddProjectHosting'
import { GeneralSettings } from '@/components/project/settings/GeneralSettings'
import { TelemetrySettings } from '@/components/project/settings/TelemetrySettings'
import NotFound from '@/components/global/NotFound'
import { ProjectAnalytics } from '@/components/project/ProjectAnalytics'
import { RedeploymentModal } from '@/components/deployments/RedeploymentModal'
import {
  ProjectDeployContext,
  type OpenDeployOptions,
} from '@/components/project/project-deploy-context'
import { ProjectDrop } from '@/pages/ProjectDrop'
import { BuildAndDeployPage } from '@/components/project-frame/BuildAndDeployPage'
import { ProjectEnvironmentBar } from '@/components/project-frame/ProjectEnvironmentBar'
import {
  ProjectFrame,
  ProjectSectionChrome,
} from '@/components/project-frame/ProjectFrame'
import { PageContainer } from '@/components/layout/PageContainer'
import {
  ProjectDeploymentsPage,
  ProjectEnvironmentsPage,
  ProjectOverviewPage,
} from '@/components/project-frame/ProjectPages'
import { ProjectRevenue } from '@/components/project/ProjectRevenue'
import { ProjectRuntime } from '@/components/project/ProjectRuntime'
import { ProjectServices } from '@/components/project/ProjectServices'
import { ProjectSettings } from '@/components/project/ProjectSettings'
import { EnvironmentVariablePage } from '@/components/project/settings/EnvironmentVariablePage'
import { EnvironmentVariablesSettings } from '@/components/project/settings/EnvironmentVariablesSettings'
import { DomainsSettings } from '@/components/project/settings/DomainsSettings'
import { ChangeRepositoryPage } from '@/components/project/settings/GitSettings'
import {
  LegacyProjectRouteRedirect,
  RenamedProjectRouteRedirect,
} from '@/components/project/LegacyProjectRouteRedirect'
import { ProjectPageNotFound } from '@/components/project/ProjectPageNotFound'
import { serviceTemplateDeployOverrides } from '@/lib/template-runtime-defaults'
import { ProjectSpeedInsights } from '@/components/project/ProjectSpeedInsights'
import { ProjectStorage } from '@/components/project/ProjectStorage'
import CronMonitors from './CronMonitors'
import { EnvironmentWorkflows } from './workflows/EnvironmentWorkflows'
import { CronJobs, MovedToCheckIns } from './CronJobs'
import ProjectFeedback from './ProjectFeedback'
import TelemetryReleases from './TelemetryReleases'
import ClientOutcomes from './ClientOutcomes'
import { SourceMapArtifacts, SourceMapCredentials } from './SourceMapArtifacts'
import { InboundFilters } from '@/components/error-tracking/InboundFilters'
import { ErrorAttachmentsSettings } from '@/components/error-tracking/ErrorAttachmentsSettings'
import { OwnershipRulesSettings } from '@/components/error-tracking/OwnershipRulesSettings'
import { ErrorAutomationSettings } from '@/components/error-tracking/ErrorAutomationSettings'
import { ProjectMonitors } from '@/components/project/ProjectMonitors'
import {
  LegacyStatusPageRedirect,
  LegacyStatusPagesRedirect,
} from '@/components/project/status-pages/ProjectStatusPages'
import { MonitorDetail } from '@/components/project/MonitorDetail'
import { ErrorTracking } from '@/components/projects/ErrorTracking'
import { ErrorTrackingSetup } from '@/components/project/setup/ErrorTrackingSetup'
import { ReachabilityPage } from './ReachabilityPage'
import { Confetti } from '@/components/ui/confetti'
import { Skeleton } from '@/components/ui/skeleton'
import { SecurityOverview } from './security/SecurityOverview'
import { ScanDetail } from './security/ScanDetail'
import { VulnerabilityDetailPage } from './security/VulnerabilityDetailPage'

import { AlertRulesManagement } from '@/components/monitoring/AlertRulesManagement'
import { AlertRuleForm } from '@/pages/AlertRuleForm'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { ReachabilityWarningBanner } from '@/components/reachability/ReachabilityWarningBanner'
import { selectLastDeployment } from '@/lib/empty-state-selectors'
import { legacyDatabasesRedirectPath } from '@/lib/project-detail-routes'
import { projectLoadState } from '@/lib/project-load-state'
import {
  readFailureExplanation,
  readFailureServerDetail,
} from '@/lib/read-failure'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  deploymentsAfterStartPath,
  projectDeploysImage,
  uploadDeployPath,
} from '@/lib/project-deploy-action'
import { useAssistantProject } from '@/components/ai/AiAssistantContext'
import { DeploymentDetails } from '@/pages/DeploymentDetails'
import { ErrorEventDetail } from './ErrorEventDetail'
import { ErrorGroupRoute } from './ErrorGroupRoute'
import { AlertRuleDetail } from './AlertRuleDetail'
import Observe from './Observe'
import RequestLogs from './RequestLogs'
import ProjectAiCrawlers from './ProjectAiCrawlers'
import Traces from './Traces'
import LogsList from './LogsList'
import Metrics from './Metrics'
import { ProjectTour } from '@/components/project/ProjectTour'
import { ProjectAgentActivity } from './AiGateway'
import { ErrorGroupAutofixRedirect } from '@/components/autofix/ErrorGroupAutofixRedirect'
import { AutopilotRunDetail } from '@/components/agents/AutopilotRunDetail'
import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import { useEffect, useMemo, useRef, useState } from 'react'
import {
  Route,
  Routes,
  useNavigate,
  useMatch,
  useParams,
  useSearchParams,
} from 'react-router'
import { Card, CardContent } from '@/components/ui/card'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { ShieldAlert } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { toast } from 'sonner'

export function ProjectDetail() {
  const { slug } = useParams()
  const showOverviewWarning = Boolean(useMatch('/projects/:slug/project'))
  const navigate = useNavigate()
  const { setBreadcrumbs } = useBreadcrumbs()
  const variableRoute = useMatch('/projects/:slug/environment-variables/*')
  const variableSubpath = variableRoute?.params['*'] ?? ''
  const [breadcrumbVariableId, breadcrumbSection] = variableSubpath.split('/')
  const [searchParams, setSearchParams] = useSearchParams()
  const [isDeployDialogOpen, setIsDeployDialogOpen] = useState(false)
  const deployOnStarted = useRef<OpenDeployOptions['onStarted']>(undefined)
  // The environment a page asked the dialog to start on ("Redeploy
  // production"); unset for the environment bar's Deploy.
  const [deployEnvironmentId, setDeployEnvironmentId] = useState<
    number | undefined
  >(undefined)

  // Check for confetti query parameter
  const showConfetti = searchParams.get('showConfetti') === 'true'
  // Uses the shared retry policy: a 404 or 403 settles at once, while a
  // transient 5xx or dropped connection is retried before the page gives up.
  const {
    data: project,
    isLoading,
    isFetching,
    error,
    refetch,
  } = useQuery({
    ...getProjectBySlugOptions({
      path: {
        slug: slug || '',
      },
    }),
    enabled: !!slug,
  })

  // The project layout owns this trail so parent refreshes cannot overwrite
  // a nested page's breadcrumbs. Reuse the detail page's query cache.
  const breadcrumbVariables = useQuery({
    ...getEnvironmentVariablesOptions({
      path: { project_id: project?.id || 0 },
    }),
    enabled:
      !!project?.id &&
      !!breadcrumbVariableId &&
      Number.isSafeInteger(Number(breadcrumbVariableId)) &&
      Number(breadcrumbVariableId) > 0,
  })
  const breadcrumbVariable = breadcrumbVariables.data?.find(
    (variable) => variable.id === Number(breadcrumbVariableId)
  )
  const variableBreadcrumbLabel =
    breadcrumbVariable?.key ||
    (breadcrumbVariables.isFetching
      ? 'Loading variable…'
      : breadcrumbVariables.isError
        ? 'Variable unavailable'
        : 'Variable not found')
  const isVariableRoute = !!variableRoute
  // ADR 069: Projects → project → Environments → <environment> → Make it
  // reachable.
  const reachabilityRoute = useMatch(
    '/projects/:slug/environments/:environment/reachability'
  )
  const reachabilityEnvironmentParam =
    reachabilityRoute?.params.environment ?? null
  const breadcrumbEnvironments = useQuery({
    ...getEnvironmentsOptions({ path: { project_id: project?.id || 0 } }),
    enabled: !!project?.id && reachabilityEnvironmentParam !== null,
  })
  const reachabilityEnvironment = reachabilityEnvironmentParam
    ? resolveEnvironmentParam(
        reachabilityEnvironmentParam,
        breadcrumbEnvironments.data ?? []
      )
    : undefined
  const reachabilityEnvironmentLabel =
    reachabilityEnvironment?.name ??
    (breadcrumbEnvironments.isFetching
      ? 'Loading environment…'
      : breadcrumbEnvironments.isError
        ? 'Environment unavailable'
        : 'Environment not found')

  const { data: lastDeploymentOrNull } = useQuery({
    ...getLastDeploymentOptions({
      path: {
        id: project?.id || 0,
      },
    }),
    select: selectLastDeployment,
    enabled: !!project?.id && project.source_type !== 'external',
    refetchInterval: (query) => {
      // `state.data` is the raw response; the deployment is `null` until the
      // first deploy.
      const data = query.state.data?.deployment
      // Poll more frequently for active deployments
      if (
        data &&
        (data.status === 'pending' ||
          data.status === 'running' ||
          data.status === 'building')
      ) {
        return 2500 // 2.5 seconds for active deployments
      }
      // Keep checking periodically for new deployments
      return 10000 // 10 seconds for completed/failed deployments
    },
    // Also refetch when window regains focus
    refetchOnWindowFocus: true,
  })
  // The API answers 200 with `deployment: null` for a project that has never
  // deployed; consumers take `undefined` for "nothing yet".
  const lastDeployment = lastDeploymentOrNull ?? undefined

  // Mutation to disable attack mode
  const queryClient = useQueryClient()
  const disableAttackMode = useMutation({
    ...updateProjectSettingsMutation(),
    onSuccess: () => {
      queryClient.invalidateQueries({
        queryKey: getProjectBySlugOptions({
          path: { slug: slug || '' },
        }).queryKey,
      })
      toast.success('Attack mode disabled successfully')
      refetch()
    },
    onError: (error: Error) => {
      toast.error(
        error.message || 'Failed to disable attack mode. Please try again.'
      )
    },
  })

  const createDeployment = useMutation({
    ...triggerProjectPipelineMutation(),
    meta: { errorTitle: 'Failed to trigger deployment' },
  })

  const deployImage = useMutation({
    ...deployFromImageMutation(),
    meta: { errorTitle: 'Failed to deploy image' },
  })

  // Register the current project so the assistant's "new chat" defaults to it.
  useAssistantProject(
    project ? { id: project.id, slug: project.slug, name: project.name } : null
  )

  const handleDisableAttackMode = () => {
    if (!project) return

    disableAttackMode.mutate({
      path: { project_id: project.id! },
      body: { attack_mode: false },
    })
  }

  const handleHeaderDeployment = async ({
    branch,
    commit,
    tag,
    environmentId,
    imageRef: editedImageRef,
  }: {
    branch?: string
    commit?: string
    tag?: string
    environmentId: number
    imageRef?: string
  }) => {
    if (!project) return

    if (projectDeploysImage(project)) {
      const savedRuntime = serviceTemplateDeployOverrides(project)
      const imageRef =
        editedImageRef?.trim() ||
        savedRuntime.image_ref ||
        lastDeployment?.metadata?.externalImageRef
      if (!imageRef) {
        toast.error('No image reference found for this service')
        return
      }
      await deployImage.mutateAsync({
        path: { project_id: project.id, environment_id: environmentId },
        body: { ...savedRuntime, image_ref: imageRef },
      })
    } else {
      await createDeployment.mutateAsync({
        path: { id: project.id },
        body: { branch, commit, tag, environment_id: environmentId },
      })
    }

    toast.success('Deployment started')
    setIsDeployDialogOpen(false)
    if (deployOnStarted.current) deployOnStarted.current(environmentId)
    else navigate(deploymentsAfterStartPath(project.slug))
  }

  // Breadcrumb shows the project (group) this service belongs to.
  const serviceGroup = useServiceGroup(project?.id).data?.group ?? null
  // The project crumb shows the project's icon, from the same media the
  // sidebar and the title row use.
  const projectId = project?.id
  const projectName = project?.name
  const projectTemplateImage = project?.service_template_image_url
  const projectSourceType = project?.source_type
  const projectIsPlugin = project?.is_plugin
  const crumbService = useMemo(
    () =>
      projectId === undefined || projectName === undefined
        ? undefined
        : {
            id: projectId,
            name: projectName,
            service_template_image_url: projectTemplateImage,
            source_type: projectSourceType,
            is_plugin: projectIsPlugin,
          },
    [
      projectId,
      projectName,
      projectTemplateImage,
      projectSourceType,
      projectIsPlugin,
    ]
  )

  useEffect(() => {
    const projectPath = `/projects/${project?.slug || slug}`
    const variablesPath = `${projectPath}/environment-variables`
    setBreadcrumbs([
      { label: 'Projects', href: '/projects' },
      ...(serviceGroup
        ? [{ label: serviceGroup.name, href: groupHref(serviceGroup.slug) }]
        : []),
      {
        label: project?.slug || `${TERMS.service.singular} details`,
        href: projectPath,
        service: crumbService,
      },
      ...(isVariableRoute
        ? [
            { label: 'Environment variables', href: variablesPath },
            ...(breadcrumbVariableId
              ? [
                  {
                    label: variableBreadcrumbLabel,
                    href: `${variablesPath}/${breadcrumbVariableId}`,
                  },
                  ...(breadcrumbSection === 'checks'
                    ? [{ label: 'Check configuration' }]
                    : []),
                ]
              : []),
          ]
        : []),
      ...(reachabilityEnvironmentParam !== null
        ? [
            { label: 'Environments', href: `${projectPath}/environments` },
            {
              label: reachabilityEnvironmentLabel,
              href: reachabilityEnvironment
                ? `${projectPath}/environments?environment=${reachabilityEnvironment.id}`
                : `${projectPath}/environments`,
            },
            { label: 'Make it reachable' },
          ]
        : []),
    ])
  }, [
    reachabilityEnvironmentParam,
    reachabilityEnvironmentLabel,
    reachabilityEnvironment,
    setBreadcrumbs,
    project?.slug,
    crumbService,
    serviceGroup,
    slug,
    isVariableRoute,
    breadcrumbVariableId,
    breadcrumbSection,
    variableBreadcrumbLabel,
  ])

  useEffect(() => {
    // Remove confetti parameter after showing
    if (showConfetti) {
      const timer = setTimeout(() => {
        searchParams.delete('showConfetti')
        setSearchParams(searchParams)
      }, 500)
      return () => clearTimeout(timer)
    }
  }, [showConfetti, searchParams, setSearchParams])

  usePageTitle(project?.slug ? `${project.slug}` : '')

  const loadState = projectLoadState({
    slug,
    error,
    isLoading,
    hasProject: !!project,
  })

  // Only a verified 404 means the project is gone. A 5xx or a dropped
  // connection says nothing about whether it exists, so those offer a retry.
  if (loadState === 'not-found') {
    return <NotFound />
  }

  // A refused read is an answer, not an outage: say the account lacks access
  // (with the server's reason) and offer no Retry, which would be refused
  // again.
  if (loadState === 'forbidden') {
    return (
      <div className="p-4 sm:p-6">
        <ReadFailure resource="Service" error={error} />
      </div>
    )
  }

  if (loadState === 'failed') {
    return (
      <div className="p-4 sm:p-6">
        <ErrorAlert
          title="Failed to load service"
          description={
            readFailureServerDetail(error) ?? readFailureExplanation(error)
          }
          retry={() => refetch()}
          retrying={isFetching}
        />
      </div>
    )
  }

  if (loadState === 'loading') {
    return (
      <div className="flex-1">
        <div className="p-0 sm:p-4 space-y-6 md:p-6">
          <div className="p-2 flex flex-col gap-4 mb-6 sm:mb-8 sm:flex-row sm:items-center sm:justify-between">
            <div className="flex items-center gap-4">
              <Skeleton className="h-8 w-8 rounded-full" />
              <div className="flex flex-wrap items-center gap-2 sm:gap-4">
                <Skeleton className="h-8 w-32" />
                <Skeleton className="h-6 w-20" />
              </div>
            </div>
            <div className="flex gap-2">
              <Skeleton className="h-9 w-24" />
              <Skeleton className="h-9 w-24" />
            </div>
          </div>

          <div className="w-full">
            <div className="relative border-b">
              <div className="max-w-screen overflow-hidden">
                <div className="relative flex items-center">
                  <div className="flex-1 overflow-x-auto no-scrollbar">
                    <div className="min-w-full">
                      <Skeleton className="h-10 w-full" />
                    </div>
                  </div>
                </div>
              </div>
            </div>
          </div>

          <div className="p-2">
            <div className="grid grid-cols-1 sm:grid-cols-3 gap-6">
              {Array.from({ length: 3 }).map((_, i) => (
                <Card key={i}>
                  <CardContent className="p-6">
                    <Skeleton className="h-4 w-24 mb-2" />
                    <div className="flex items-baseline gap-2">
                      <Skeleton className="h-8 w-16" />
                      <Skeleton className="h-4 w-32" />
                    </div>
                  </CardContent>
                </Card>
              ))}
            </div>

            <Card className="mt-6">
              <CardContent className="p-6">
                <div className="grid gap-4">
                  <Skeleton className="h-6 w-24" />
                  <Skeleton className="h-4 w-64" />
                  <div className="flex items-center gap-2">
                    <Skeleton className="h-6 w-20" />
                    <Skeleton className="h-4 w-32" />
                  </div>
                </div>
              </CardContent>
            </Card>
          </div>
        </div>
      </div>
    )
  }
  if (!project) {
    return <NotFound />
  }

  if (project.source_type === 'external') {
    return (
      <ProjectFrame project={project}>
        <div className="flex h-full min-w-0 flex-col overflow-hidden">
          <MonitoringProjectHeader project={project} />
          <div
            data-console-scroll
            className="min-w-0 flex-1 overflow-y-auto overflow-x-hidden"
          >
            <PageContainer innerClassName="space-y-0">
              <ProjectSectionChrome project={project}>
                <Routes>
                  <Route index element={<RedirectWithQuery to="project" />} />
                  {['project', 'integrations', 'setup'].map((path) => (
                    <Route
                      key={path}
                      path={path}
                      element={<MonitoringProjectOverview project={project} />}
                    />
                  ))}
                  <Route
                    path="hosting"
                    element={<AddProjectHosting project={project} />}
                  />
                  {[
                    'connect-repository',
                    'connect-repository/connections/:connectionId',
                    'connect-repository/connections/:connectionId/repositories/:repositoryId',
                  ].map((path) => (
                    <Route
                      key={path}
                      path={path}
                      element={
                        <ChangeRepositoryPage
                          project={project}
                          refetch={refetch}
                        />
                      }
                    />
                  ))}
                  <Route
                    path="analytics/*"
                    element={
                      <ProjectAnalytics key={project.id} project={project} />
                    }
                  />
                  <Route
                    path="speed"
                    element={<ProjectSpeedInsights project={project} />}
                  />
                  <Route
                    path="revenue"
                    element={<ProjectRevenue project={project} />}
                  />
                  <Route
                    path="errors"
                    element={<ErrorTracking project={project} />}
                  />
                  <Route
                    path="errors/impact"
                    element={<ErrorImpact project={project} />}
                  />
                  <Route
                    path="errors/setup"
                    element={<ErrorTrackingSetup project={project} />}
                  />
                  <Route
                    path="errors/alert-rules"
                    element={<AlertRulesManagement projectId={project.id} />}
                  />
                  <Route
                    path="errors/alert-rules/new"
                    element={
                      <AlertRuleForm
                        projectId={project.id}
                        projectName={project.name}
                      />
                    }
                  />
                  <Route
                    path="errors/alert-rules/:ruleId"
                    element={
                      <AlertRuleDetail
                        projectId={project.id}
                        projectSlug={project.slug}
                      />
                    }
                  />
                  <Route
                    path="errors/alert-rules/:ruleId/edit"
                    element={
                      <AlertRuleForm
                        projectId={project.id}
                        projectName={project.name}
                      />
                    }
                  />
                  <Route
                    path="errors/source-maps"
                    element={<SourceMapArtifacts project={project} />}
                  />
                  <Route
                    path="errors/source-maps/credentials"
                    element={<SourceMapCredentials project={project} />}
                  />
                  <Route
                    path="errors/inbound-filters"
                    element={<InboundFilters projectId={project.id} />}
                  />
                  <Route
                    path="errors/attachments"
                    element={
                      <ErrorAttachmentsSettings projectId={project.id} />
                    }
                  />
                  <Route
                    path="errors/ownership"
                    element={<OwnershipRulesSettings projectId={project.id} />}
                  />
                  <Route
                    path="errors/automation"
                    element={
                      <ErrorAutomationSettings
                        projectId={project.id}
                        projectSlug={project.slug}
                      />
                    }
                  />
                  <Route
                    path="errors/:errorGroupId"
                    element={<ErrorGroupRoute project={project} />}
                  />
                  <Route
                    path="errors/:errorGroupId/event/:eventId"
                    element={<ErrorEventDetail project={project} />}
                  />
                  <Route
                    path="traces/*"
                    element={<Traces project={project} />}
                  />
                  <Route
                    path="client-outcomes"
                    element={<ClientOutcomes project={project} />}
                  />
                  <Route
                    path="releases"
                    element={<TelemetryReleases project={project} />}
                  />
                  <Route
                    path="ai-gateway"
                    element={
                      <ProjectAgentActivity
                        projectId={project.id}
                        projectSlug={project.slug}
                      />
                    }
                  />
                  <Route
                    path="telemetry-logs"
                    element={<LogsList project={project} />}
                  />
                  <Route
                    path="metrics/*"
                    element={<Metrics project={project} />}
                  />
                  <Route
                    path="errors/feedback/*"
                    element={<ProjectFeedback project={project} />}
                  />
                  {/* An external service runs no jobs of its own, so there
                      is no Cron jobs page; its old monitor links (under
                      cron-jobs/) moved to Check-ins. */}
                  <Route
                    path="cron-jobs/:monitorId/*"
                    element={<MovedToCheckIns project={project} />}
                  />
                  <Route
                    path="check-ins/*"
                    element={<CronMonitors project={project} />}
                  />
                  <Route
                    path="monitors"
                    element={<ProjectMonitors project={project} />}
                  />
                  <Route
                    path="monitors/:monitorId"
                    element={<MonitorDetail project={project} />}
                  />
                  <Route
                    path="status-pages"
                    element={<LegacyStatusPagesRedirect />}
                  />
                  <Route
                    path="status-pages/:statusPageId"
                    element={<LegacyStatusPageRedirect />}
                  />
                  <Route
                    path="settings/telemetry"
                    element={<TelemetrySettings project={project} />}
                  />
                  {/* General settings has its own route so links to it never
                  depend on the fallback below, which stands in for the
                  hosting-only settings pages a monitoring project lacks. */}
                  {['settings/general', 'settings/*'].map((path) => (
                    <Route
                      key={path}
                      path={path}
                      element={
                        <GeneralSettings project={project} refetch={refetch} />
                      }
                    />
                  ))}
                  <Route
                    path="*"
                    element={<AddProjectHosting project={project} />}
                  />
                </Routes>
              </ProjectSectionChrome>
            </PageContainer>
          </div>
        </div>
      </ProjectFrame>
    )
  }

  const openDeploy = (options?: OpenDeployOptions) => {
    const uploadPath = uploadDeployPath(project, options)
    if (uploadPath) {
      navigate(uploadPath)
      return
    }
    setDeployEnvironmentId(options?.environmentId)
    deployOnStarted.current = options?.onStarted
    setIsDeployDialogOpen(true)
  }
  const handleDeployClick = () => openDeploy()

  const page = (
    <div className="flex h-full w-full overflow-hidden">
      <Confetti active={showConfetti} duration={4000} particleCount={100} />
      <div className="flex flex-1 flex-col overflow-hidden min-w-0">
        <ProjectEnvironmentBar project={project} onDeploy={handleDeployClick} />
        <RedeploymentModal
          project={project}
          isOpen={isDeployDialogOpen}
          onClose={() => setIsDeployDialogOpen(false)}
          onConfirm={handleHeaderDeployment}
          mode="new"
          defaultBranch={project.main_branch}
          defaultEnvironment={deployEnvironmentId}
          imageRef={
            serviceTemplateDeployOverrides(project).image_ref ??
            lastDeployment?.metadata?.externalImageRef
          }
          imageFromEnvironment={
            !serviceTemplateDeployOverrides(project).image_ref
          }
          isLoading={createDeployment.isPending || deployImage.isPending}
        />
        <div
          data-console-scroll
          className="flex-1 overflow-y-auto overflow-x-hidden"
        >
          {/* One column for every page of the service, holding the banners,
              the tabs and the page, so they line up and do not move from
              page to page. */}
          <PageContainer innerClassName="space-y-0">
            {/* Attack Mode Banner */}
            {(project as typeof project & { attack_mode?: boolean })
              .attack_mode && (
              <Alert className="mb-4 border-primary bg-primary/10">
                <ShieldAlert className="h-4 w-4 text-primary" />
                <AlertDescription className="flex items-center justify-between gap-3">
                  <span className="text-foreground">
                    Attack Mode is enabled for this service
                  </span>
                  <Button
                    variant="ghost"
                    size="sm"
                    className="h-7 px-2 text-primary hover:bg-primary/20"
                    onClick={handleDisableAttackMode}
                    disabled={disableAttackMode.isPending}
                  >
                    {disableAttackMode.isPending ? 'Disabling...' : 'Disable'}
                  </Button>
                </AlertDescription>
              </Alert>
            )}
            <ReachabilityWarningBanner
              warning={
                showOverviewWarning ? project.reachability_warning : null
              }
              projectSlug={project.slug}
              projectId={project.id}
              className="mb-4"
            />
            <ProjectTour />
            <ProjectSectionChrome project={project}>
              <Routes>
                <Route index element={<RedirectWithQuery to="project" />} />
                <Route
                  path="hosting"
                  element={<RedirectWithQuery to="../settings/delivery" />}
                />
                <Route
                  path="integrations"
                  element={<MonitoringProjectOverview project={project} />}
                />
                <Route
                  path="project"
                  element={
                    <ProjectOverviewPage
                      project={project}
                      lastDeployment={lastDeployment}
                    />
                  }
                />
                <Route
                  path="tools"
                  element={<RedirectWithQuery to="../settings/general" />}
                />
                <Route
                  path="setup"
                  element={
                    <LegacyProjectRouteRedirect
                      projectSlug={project.slug}
                      route="setup"
                    />
                  }
                />
                <Route
                  path="deployments"
                  element={<ProjectDeploymentsPage project={project} />}
                />
                <Route
                  path="build-deploy"
                  element={
                    <BuildAndDeployPage project={project} refetch={refetch} />
                  }
                />
                <Route
                  path="deployments/:deploymentId"
                  element={<DeploymentDetails project={project} />}
                />
                <Route
                  path="drop"
                  element={<ProjectDrop project={project} />}
                />
                <Route
                  path="environment-variables"
                  element={<EnvironmentVariablesSettings project={project} />}
                />
                <Route
                  path="environment-variables/:variableId"
                  element={<EnvironmentVariablePage project={project} />}
                />
                <Route
                  path="environment-variables/:variableId/checks"
                  element={
                    <EnvironmentVariablePage project={project} configure />
                  }
                />
                <Route
                  path="flags"
                  element={
                    <LegacyProjectRouteRedirect
                      projectSlug={project.slug}
                      route="flags"
                    />
                  }
                />
                <Route
                  path="domains"
                  element={<DomainsSettings project={project} />}
                />
                <Route
                  path="git"
                  element={
                    <LegacyProjectRouteRedirect
                      projectSlug={project.slug}
                      route="git"
                    />
                  }
                />
                <Route
                  path="build"
                  element={
                    <LegacyProjectRouteRedirect
                      projectSlug={project.slug}
                      route="build"
                    />
                  }
                />
                <Route
                  path="git/change-repository"
                  element={
                    <RedirectWithQuery
                      to={`/projects/${project.slug}/connect-repository`}
                    />
                  }
                />
                <Route
                  path="connect-repository"
                  element={
                    <ChangeRepositoryPage project={project} refetch={refetch} />
                  }
                />
                <Route
                  path="connect-repository/connections/:connectionId"
                  element={
                    <ChangeRepositoryPage project={project} refetch={refetch} />
                  }
                />
                <Route
                  path="connect-repository/connections/:connectionId/repositories/:repositoryId"
                  element={
                    <ChangeRepositoryPage project={project} refetch={refetch} />
                  }
                />
                <Route
                  path="analytics/*"
                  element={
                    <ProjectAnalytics key={project.id} project={project} />
                  }
                />
                <Route
                  path="storage"
                  element={<ProjectStorage project={project} />}
                />
                <Route
                  path="databases"
                  element={
                    <RedirectWithQuery
                      to={legacyDatabasesRedirectPath(project.slug)}
                    />
                  }
                />
                <Route
                  path="services/*"
                  element={<ProjectServices project={project} />}
                />
                <Route
                  path="runtime"
                  element={<ProjectRuntime project={project} />}
                />
                <Route
                  path="activity"
                  element={<Observe project={project} />}
                />
                {/* The Activity page's former URL, kept for bookmarks. */}
                <Route
                  path="observe/*"
                  element={
                    <RenamedProjectRouteRedirect
                      projectSlug={project.slug}
                      from="observe"
                      to="activity"
                    />
                  }
                />
                <Route
                  path="settings/*"
                  element={
                    <ProjectSettings project={project} refetch={refetch} />
                  }
                />
                <Route
                  path="speed"
                  element={<ProjectSpeedInsights project={project} />}
                />
                <Route
                  path="logs/*"
                  element={
                    <RenamedProjectRouteRedirect
                      projectSlug={project.slug}
                      from="logs"
                      to="request-logs"
                    />
                  }
                />
                <Route
                  path="request-logs/*"
                  element={<RequestLogs project={project} />}
                />
                <Route
                  path="ai-crawlers"
                  element={<ProjectAiCrawlers project={project} />}
                />
                <Route
                  path="errors/feedback/*"
                  element={<ProjectFeedback project={project} />}
                />
                <Route
                  path="durable-workflows"
                  element={<EnvironmentWorkflows project={project} />}
                />
                <Route
                  path="cron-jobs"
                  element={<CronJobs project={project} />}
                />
                <Route
                  path="cron-jobs/*"
                  element={<MovedToCheckIns project={project} />}
                />
                <Route
                  path="check-ins/*"
                  element={<CronMonitors project={project} />}
                />
                <Route
                  path="monitors"
                  element={<ProjectMonitors project={project} />}
                />
                <Route
                  path="monitors/:monitorId"
                  element={<MonitorDetail project={project} />}
                />
                <Route
                  path="status-pages"
                  element={<LegacyStatusPagesRedirect />}
                />
                <Route
                  path="status-pages/:statusPageId"
                  element={<LegacyStatusPageRedirect />}
                />
                <Route path="traces/*" element={<Traces project={project} />} />
                <Route
                  path="client-outcomes"
                  element={<ClientOutcomes project={project} />}
                />
                <Route
                  path="releases"
                  element={<TelemetryReleases project={project} />}
                />
                <Route
                  path="telemetry-logs"
                  element={<LogsList project={project} />}
                />
                <Route
                  path="metrics/*"
                  element={<Metrics project={project} />}
                />
                {/* Dashboards moved under the unified Metrics surface; redirect
                  any lingering /dashboards links. */}
                <Route
                  path="dashboards/*"
                  element={<RedirectWithQuery to="../metrics/dashboards" />}
                />
                <Route
                  path="ai-gateway"
                  element={
                    <ProjectAgentActivity
                      projectId={project.id}
                      projectSlug={project.slug}
                    />
                  }
                />
                <Route
                  path="revenue"
                  element={<ProjectRevenue project={project} />}
                />
                <Route
                  path="agents"
                  element={
                    <LegacyProjectRouteRedirect
                      projectSlug={project.slug}
                      route="agents"
                    />
                  }
                />
                {/* Workflow definitions were retired; autofix runs still open
                    at agents/:runId below. */}
                <Route
                  path="agents/detail/*"
                  element={
                    <LegacyProjectRouteRedirect
                      projectSlug={project.slug}
                      route="agents"
                    />
                  }
                />
                <Route
                  path="agents/:runId"
                  element={<AutopilotRunDetail project={project} />}
                />
                <Route
                  path="autofixer"
                  element={
                    <LegacyProjectRouteRedirect
                      projectSlug={project.slug}
                      route="autofixer"
                    />
                  }
                />
                <Route
                  path="errors"
                  element={<ErrorTracking project={project} />}
                />
                <Route
                  path="errors/impact"
                  element={<ErrorImpact project={project} />}
                />
                <Route
                  path="errors/setup"
                  element={<ErrorTrackingSetup project={project} />}
                />
                <Route
                  path="errors/alert-rules"
                  element={<AlertRulesManagement projectId={project.id} />}
                />
                <Route
                  path="errors/alert-rules/new"
                  element={
                    <AlertRuleForm
                      projectId={project.id}
                      projectName={project.name}
                    />
                  }
                />
                <Route
                  path="errors/alert-rules/:ruleId"
                  element={
                    <AlertRuleDetail
                      projectId={project.id}
                      projectSlug={project.slug}
                    />
                  }
                />
                <Route
                  path="errors/alert-rules/:ruleId/edit"
                  element={
                    <AlertRuleForm
                      projectId={project.id}
                      projectName={project.name}
                    />
                  }
                />
                <Route
                  path="errors/source-maps"
                  element={<SourceMapArtifacts project={project} />}
                />
                <Route
                  path="errors/source-maps/credentials"
                  element={<SourceMapCredentials project={project} />}
                />
                <Route
                  path="errors/inbound-filters"
                  element={<InboundFilters projectId={project.id} />}
                />
                <Route
                  path="errors/attachments"
                  element={<ErrorAttachmentsSettings projectId={project.id} />}
                />
                <Route
                  path="errors/ownership"
                  element={<OwnershipRulesSettings projectId={project.id} />}
                />
                <Route
                  path="errors/automation"
                  element={
                    <ErrorAutomationSettings
                      projectId={project.id}
                      projectSlug={project.slug}
                    />
                  }
                />
                <Route
                  path="errors/:errorGroupId"
                  element={<ErrorGroupRoute project={project} />}
                />
                <Route
                  path="errors/:errorGroupId/autofix"
                  element={<ErrorGroupAutofixRedirect />}
                />
                <Route
                  path="errors/:errorGroupId/event/:eventId"
                  element={<ErrorEventDetail project={project} />}
                />
                <Route
                  path="security"
                  element={<SecurityOverview project={project} />}
                />
                <Route path="security/scans/:scanId" element={<ScanDetail />} />
                <Route
                  path="security/scans/:scanId/vulnerabilities/:vulnId"
                  element={<VulnerabilityDetailPage />}
                />
                {/* ADR 069: Make it reachable, one URL per environment. */}
                <Route
                  path="environments/:environment/reachability"
                  element={<ReachabilityPage project={project} />}
                />
                <Route
                  path="environments/*"
                  element={<ProjectEnvironmentsPage project={project} />}
                />
                <Route
                  path="*"
                  element={<ProjectPageNotFound project={project} />}
                />
              </Routes>
            </ProjectSectionChrome>
          </PageContainer>
        </div>
      </div>
    </div>
  )

  return (
    <ProjectFrame project={project}>
      <ProjectDeployContext.Provider value={{ openDeploy }}>
        {page}
      </ProjectDeployContext.Provider>
    </ProjectFrame>
  )
}
