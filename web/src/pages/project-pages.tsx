// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The pages of a service (`/projects/:slug/*`), each downloaded when it is
 * opened instead of all of them with the first one.
 *
 * A page added here needs its path in `PAGES_BY_PATH`, so it downloads beside
 * the service's frame and not after it, and stays in `ALL_PAGES`, so the tabs
 * of a service already open keep working while Temps is upgraded.
 */

import { matchPath } from 'react-router'
import { PageSkeleton } from '@/components/layout/AppLoadingScreen'
import { lazyPage, type AnyComponent, type LazyPage } from '@/lib/lazy-page'

function page<C extends AnyComponent>(
  load: () => Promise<{ default: C }>
): LazyPage<C> {
  return lazyPage(load, { fallback: <PageSkeleton /> })
}

export const AddProjectHosting = page(() =>
  import('@/components/project/AddProjectHosting').then((m) => ({
    default: m.AddProjectHosting,
  }))
)
export const AlertRuleDetail = page(() =>
  import('./AlertRuleDetail').then((m) => ({ default: m.AlertRuleDetail }))
)
export const AlertRuleForm = page(() =>
  import('./AlertRuleForm').then((m) => ({ default: m.AlertRuleForm }))
)
export const AlertRulesManagement = page(() =>
  import('@/components/monitoring/AlertRulesManagement').then((m) => ({
    default: m.AlertRulesManagement,
  }))
)
export const AutopilotRunDetail = page(() =>
  import('@/components/agents/AutopilotRunDetail').then((m) => ({
    default: m.AutopilotRunDetail,
  }))
)
export const BuildAndDeployPage = page(() =>
  import('@/components/project-frame/BuildAndDeployPage').then((m) => ({
    default: m.BuildAndDeployPage,
  }))
)
export const ChangeRepositoryPage = page(() =>
  import('@/components/project/settings/GitSettings').then((m) => ({
    default: m.ChangeRepositoryPage,
  }))
)
export const ClientOutcomes = page(() => import('./ClientOutcomes'))
export const CronJobs = page(() =>
  import('./CronJobs').then((m) => ({ default: m.CronJobs }))
)
export const MovedToCheckIns = page(() =>
  import('./CronJobs').then((m) => ({ default: m.MovedToCheckIns }))
)
export const CronMonitors = page(() => import('./CronMonitors'))
export const DeploymentDetails = page(() =>
  import('./DeploymentDetails').then((m) => ({ default: m.DeploymentDetails }))
)
export const DomainsSettings = page(() =>
  import('@/components/project/settings/DomainsSettings').then((m) => ({
    default: m.DomainsSettings,
  }))
)
export const EnvironmentVariablePage = page(() =>
  import('@/components/project/settings/EnvironmentVariablePage').then((m) => ({
    default: m.EnvironmentVariablePage,
  }))
)
export const EnvironmentVariablesSettings = page(() =>
  import('@/components/project/settings/EnvironmentVariablesSettings').then(
    (m) => ({ default: m.EnvironmentVariablesSettings })
  )
)
export const EnvironmentWorkflows = page(() =>
  import('./workflows/EnvironmentWorkflows').then((m) => ({
    default: m.EnvironmentWorkflows,
  }))
)
export const ErrorAttachmentsSettings = page(() =>
  import('@/components/error-tracking/ErrorAttachmentsSettings').then((m) => ({
    default: m.ErrorAttachmentsSettings,
  }))
)
export const ErrorAutomationSettings = page(() =>
  import('@/components/error-tracking/ErrorAutomationSettings').then((m) => ({
    default: m.ErrorAutomationSettings,
  }))
)
export const ErrorEventDetail = page(() =>
  import('./ErrorEventDetail').then((m) => ({ default: m.ErrorEventDetail }))
)
export const ErrorGroupRoute = page(() =>
  import('./ErrorGroupRoute').then((m) => ({ default: m.ErrorGroupRoute }))
)
export const ErrorImpact = page(() =>
  import('@/components/errors/ErrorImpact').then((m) => ({
    default: m.ErrorImpact,
  }))
)
export const ErrorTracking = page(() =>
  import('@/components/projects/ErrorTracking').then((m) => ({
    default: m.ErrorTracking,
  }))
)
export const ErrorTrackingSetup = page(() =>
  import('@/components/project/setup/ErrorTrackingSetup').then((m) => ({
    default: m.ErrorTrackingSetup,
  }))
)
export const GeneralSettings = page(() =>
  import('@/components/project/settings/GeneralSettings').then((m) => ({
    default: m.GeneralSettings,
  }))
)
export const InboundFilters = page(() =>
  import('@/components/error-tracking/InboundFilters').then((m) => ({
    default: m.InboundFilters,
  }))
)
export const LogsList = page(() => import('./LogsList'))
export const Metrics = page(() => import('./Metrics'))
export const MonitorDetail = page(() =>
  import('@/components/project/MonitorDetail').then((m) => ({
    default: m.MonitorDetail,
  }))
)
export const MonitoringProjectOverview = page(() =>
  import('@/components/project/MonitoringProjectOverview').then((m) => ({
    default: m.MonitoringProjectOverview,
  }))
)
export const Observe = page(() => import('./Observe'))
export const OwnershipRulesSettings = page(() =>
  import('@/components/error-tracking/OwnershipRulesSettings').then((m) => ({
    default: m.OwnershipRulesSettings,
  }))
)
export const ProjectAgentActivity = page(() =>
  import('./AiGateway').then((m) => ({ default: m.ProjectAgentActivity }))
)
export const ProjectAiCrawlers = page(() => import('./ProjectAiCrawlers'))
export const ProjectAnalytics = page(() =>
  import('@/components/project/ProjectAnalytics').then((m) => ({
    default: m.ProjectAnalytics,
  }))
)
export const ProjectDeploymentsPage = page(() =>
  import('@/components/project-frame/ProjectDeploymentsPage').then((m) => ({
    default: m.ProjectDeploymentsPage,
  }))
)
export const ProjectDrop = page(() =>
  import('./ProjectDrop').then((m) => ({ default: m.ProjectDrop }))
)
export const ProjectEnvironmentsPage = page(() =>
  import('@/components/project-frame/ProjectEnvironmentsPage').then((m) => ({
    default: m.ProjectEnvironmentsPage,
  }))
)
export const ProjectFeedback = page(() => import('./ProjectFeedback'))
export const ProjectMonitors = page(() =>
  import('@/components/project/ProjectMonitors').then((m) => ({
    default: m.ProjectMonitors,
  }))
)
export const ProjectOverviewPage = page(() =>
  import('@/components/project-frame/ProjectOverviewPage').then((m) => ({
    default: m.ProjectOverviewPage,
  }))
)
export const ProjectRevenue = page(() =>
  import('@/components/project/ProjectRevenue').then((m) => ({
    default: m.ProjectRevenue,
  }))
)
export const ProjectRuntime = page(() =>
  import('@/components/project/ProjectRuntime').then((m) => ({
    default: m.ProjectRuntime,
  }))
)
export const ProjectServices = page(() =>
  import('@/components/project/ProjectServices').then((m) => ({
    default: m.ProjectServices,
  }))
)
export const ProjectSettings = page(() =>
  import('@/components/project/ProjectSettings').then((m) => ({
    default: m.ProjectSettings,
  }))
)
export const ProjectSpeedInsights = page(() =>
  import('@/components/project/ProjectSpeedInsights').then((m) => ({
    default: m.ProjectSpeedInsights,
  }))
)
export const ProjectStorage = page(() =>
  import('@/components/project/ProjectStorage').then((m) => ({
    default: m.ProjectStorage,
  }))
)
export const ReachabilityPage = page(() =>
  import('./ReachabilityPage').then((m) => ({ default: m.ReachabilityPage }))
)
export const RequestLogs = page(() => import('./RequestLogs'))
export const ScanDetail = page(() =>
  import('./security/ScanDetail').then((m) => ({ default: m.ScanDetail }))
)
export const SecurityOverview = page(() =>
  import('./security/SecurityOverview').then((m) => ({
    default: m.SecurityOverview,
  }))
)
export const SourceMapArtifacts = page(() =>
  import('./SourceMapArtifacts').then((m) => ({
    default: m.SourceMapArtifacts,
  }))
)
export const SourceMapCredentials = page(() =>
  import('./SourceMapArtifacts').then((m) => ({
    default: m.SourceMapCredentials,
  }))
)
export const TelemetryReleases = page(() => import('./TelemetryReleases'))
export const TelemetrySettings = page(() =>
  import('@/components/project/settings/TelemetrySettings').then((m) => ({
    default: m.TelemetrySettings,
  }))
)
export const Traces = page(() => import('./Traces'))
export const VulnerabilityDetailPage = page(() =>
  import('./security/VulnerabilityDetailPage').then((m) => ({
    default: m.VulnerabilityDetailPage,
  }))
)

type Page = LazyPage<AnyComponent>

/**
 * Which page a path below `/projects/:slug/` shows, for starting its download
 * early. The first match wins. It decides nothing else: a path missing here
 * still opens, its page just starts downloading later.
 */
const PAGES_BY_PATH: [path: string, page: Page][] = [
  ['', ProjectOverviewPage],
  ['project', ProjectOverviewPage],
  ['integrations', MonitoringProjectOverview],
  ['deployments', ProjectDeploymentsPage],
  ['deployments/:deploymentId', DeploymentDetails],
  ['build-deploy', BuildAndDeployPage],
  ['drop', ProjectDrop],
  ['hosting', AddProjectHosting],
  ['connect-repository/*', ChangeRepositoryPage],
  ['environment-variables', EnvironmentVariablesSettings],
  ['environment-variables/*', EnvironmentVariablePage],
  ['domains', DomainsSettings],
  ['environments/:environment/reachability', ReachabilityPage],
  ['environments/*', ProjectEnvironmentsPage],
  ['analytics/*', ProjectAnalytics],
  ['speed', ProjectSpeedInsights],
  ['revenue', ProjectRevenue],
  ['storage', ProjectStorage],
  ['services/*', ProjectServices],
  ['runtime', ProjectRuntime],
  ['activity', Observe],
  ['settings/telemetry', TelemetrySettings],
  ['settings/*', ProjectSettings],
  ['request-logs/*', RequestLogs],
  ['ai-crawlers', ProjectAiCrawlers],
  ['ai-gateway', ProjectAgentActivity],
  ['durable-workflows', EnvironmentWorkflows],
  ['cron-jobs', CronJobs],
  ['cron-jobs/*', MovedToCheckIns],
  ['check-ins/*', CronMonitors],
  ['monitors', ProjectMonitors],
  ['monitors/:monitorId', MonitorDetail],
  ['traces/*', Traces],
  ['client-outcomes', ClientOutcomes],
  ['releases', TelemetryReleases],
  ['telemetry-logs', LogsList],
  ['metrics/*', Metrics],
  ['agents/:runId', AutopilotRunDetail],
  ['errors', ErrorTracking],
  ['errors/impact', ErrorImpact],
  ['errors/setup', ErrorTrackingSetup],
  ['errors/alert-rules', AlertRulesManagement],
  ['errors/alert-rules/new', AlertRuleForm],
  ['errors/alert-rules/:ruleId', AlertRuleDetail],
  ['errors/alert-rules/:ruleId/edit', AlertRuleForm],
  ['errors/source-maps', SourceMapArtifacts],
  ['errors/source-maps/credentials', SourceMapCredentials],
  ['errors/inbound-filters', InboundFilters],
  ['errors/attachments', ErrorAttachmentsSettings],
  ['errors/ownership', OwnershipRulesSettings],
  ['errors/automation', ErrorAutomationSettings],
  ['errors/feedback/*', ProjectFeedback],
  ['errors/:errorGroupId', ErrorGroupRoute],
  ['errors/:errorGroupId/event/:eventId', ErrorEventDetail],
  ['security', SecurityOverview],
  ['security/scans/:scanId', ScanDetail],
  ['security/scans/:scanId/vulnerabilities/:vulnId', VulnerabilityDetailPage],
]

/** Every page, the ones only an external service has included. */
export const ALL_PAGES: Page[] = [
  ...new Set([...PAGES_BY_PATH.map(([, page]) => page), GeneralSettings]),
]

/** `/projects/<one of these>` is a page of its own, not a service. */
const NOT_A_SERVICE = /^\/projects\/(new|import|import-wizard)(\/|$)/

/** The service page a URL opens, or `undefined` when it opens none. */
export function projectPageFor(pathname: string): Page | undefined {
  if (NOT_A_SERVICE.test(pathname)) return undefined
  return PAGES_BY_PATH.find(([path]) =>
    matchPath(`/projects/:slug/${path}`, pathname)
  )?.[1]
}
