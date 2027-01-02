// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ASSISTANT_URL } from '@/lib/assistant-entry'
import { fillsContentBox, PLUGIN_PAGE_ROUTE } from '@/lib/content-box'
import { RedirectWithQuery } from '@/components/routing/RedirectWithQuery'
import { RetiredAiWorkspaceRedirect } from '@/components/routing/RetiredAiWorkspaceRedirect'
import { CommandPalette } from '@/components/command/CommandPalette'
import {
  BannerBoundary,
  CompactErrorFallback,
  ErrorBoundary,
  ErrorFallback,
  RouteQueryFailureBanner,
} from '@/components/error'
import { ThemeProvider } from '@/components/providers/ThemeProvider'
import { ThemeWrapper } from '@/components/theme/ThemeWrapper'
import { ProjectsProvider } from '@/contexts/ProjectsContext'
import { PresetProvider } from '@/contexts/PresetContext'
import { PluginsProvider } from '@/contexts/PluginsContext'
import {
  ConsoleExtensionsProvider,
  useConsoleExtensions,
  type ConsoleExtensions,
} from '@temps-sdk/console-kit'
import {
  MutationCache,
  QueryCache,
  QueryClient,
  QueryClientProvider,
} from '@tanstack/react-query'
import { getCurrentUser } from '@/api/client'
import { getCurrentUserOptions } from '@/api/client/@tanstack/react-query.gen'
import { createSessionActivity, watchInput } from '@/lib/session-activity'
import { WHATS_NEW_URL, useWhatsNewBaseline } from '@/lib/whats-new/seen'
import { Suspense, useEffect, type ReactNode } from 'react'
import {
  BrowserRouter,
  Navigate,
  Route,
  Routes,
  useLocation,
} from 'react-router'
import { toast, Toaster } from 'sonner'
import { gitProviderSetupPath, problemSetupPath } from '@/lib/api-problem'
import {
  approvalRequiredToast,
  isApprovalRequired,
  isApprovalsQuery,
} from '@/lib/approvals'
import { useScrollToLinkedSection } from '@/hooks/useOpenSectionFromHash'
import {
  nodeCapabilityQueryKey,
  type NodeCapability,
} from '@/hooks/useNodeCapability'
import {
  canAddWorkerNode,
  WORKER_NODE_ASK_ADMIN_MESSAGE,
  WORKER_NODE_REQUIRED_ERROR_CODE,
  WORKER_NODE_REQUIRED_MESSAGE,
  WORKER_NODE_REQUIRED_TITLE,
  sameOriginSetupPath,
} from '@/lib/worker-nodes'
import { ProblemDetails } from './api/client'
import { client } from './api/client/client.gen'
import { attachHttpStatus } from './lib/http-error-status'
import {
  installUnhandledRejectionReporter,
  markErrorReported,
} from './lib/unhandled-rejections'
import { announceMutationFailure } from './lib/mutation-error-toast'
import { shouldRetryQuery } from './lib/query-retry'
import { lazyPage as lazy } from './lib/lazy-page'
import { projectPageFor } from './pages/project-pages'
import { Header } from './components/dashboard/Header'
import { useVisualViewportFit } from './hooks/useVisualViewportFit'
import AppSidebar from './components/dashboard/Sidebar'
import { ComposeVersionAlert } from './components/alerts/ComposeVersionAlert'
import { DiskSpaceAlert } from './components/alerts/DiskSpaceAlert'
import { UpdateAvailableBanner } from './components/alerts/UpdateAvailableBanner'
import { AiHarnessPendingBanner } from './components/alerts/AiHarnessPendingBanner'
import {
  AppLoadingScreen,
  PageSkeleton,
} from './components/layout/AppLoadingScreen'
import { AcmeContactEmailBanner } from './components/alerts/AcmeContactEmailBanner'
import { AccountEmailSetupBanner } from './components/alerts/AccountEmailSetupBanner'
import { UploadedImageNamesBanner } from './components/alerts/UploadedImageNamesBanner'
import { ConsoleOpenBanner } from './components/alerts/ConsoleOpenBanner'
import { EncryptionKeyBanner } from './components/alerts/EncryptionKeyBanner'
import { UnenforcedRulesBanner } from './components/alerts/UnenforcedRulesBanner'
import { ControlPlaneReachBanner } from './components/alerts/ControlPlaneReachBanner'
import { ProtectedLayout } from './components/layout/ProtectedLayout'
import SandboxPreviewAccess from './pages/SandboxPreviewAccess'
import { SettingsLayout } from './components/settings/SettingsLayout'
import { ServerAreaChrome } from './components/navigation/ServerAreaChrome'
import { SidebarInset, SidebarProvider } from './components/ui/sidebar'
import { AiAssistantProvider } from './components/ai/AiAssistantContext'
import { AutofixOnboardingProvider } from './components/autofixer/AutofixOnboardingContext'
import { AutofixOnboardingDialog } from './components/autofixer/AutofixOnboardingDialog'
import { AiAssistantDock } from './components/ai/AiAssistantDock'
import { AuthProvider } from './contexts/AuthContext'
import { BreadcrumbProvider } from './contexts/BreadcrumbContext'
import { PlatformAccessProvider } from './contexts/PlatformAccessContext'
import './globals.css'
// Lazy load all pages
const PluginPage = lazy(() =>
  import('./pages/plugins/PluginPage').then((m) => ({
    default: m.PluginPage,
  }))
)
const Server = lazy(() =>
  import('./pages/Server').then((m) => ({
    default: m.Server,
  }))
)
const Monitoring = lazy(() =>
  import('./pages/Monitoring').then((m) => ({
    default: m.Monitoring,
  }))
)
const NotificationRouteForm = lazy(() =>
  import('./pages/NotificationRouteForm').then((m) => ({
    default: m.NotificationRouteForm,
  }))
)
const EditNotificationProvider = lazy(() =>
  import('./pages/EditNotificationProvider').then((m) => ({
    default: m.EditNotificationProvider,
  }))
)
const AddNotificationProvider = lazy(() =>
  import('./pages/AddNotificationProvider').then((m) => ({
    default: m.AddNotificationProvider,
  }))
)
const MonitoringSettings = lazy(() =>
  import('./components/monitoring/MonitoringSettings').then((m) => ({
    default: m.MonitoringSettings,
  }))
)
const Account = lazy(() =>
  import('./pages/Account').then((m) => ({ default: m.Account }))
)
const Setup = lazy(() =>
  import('./pages/Setup').then((m) => ({ default: m.Setup }))
)
// Loaded on demand: the page's chunk carries the bundled release notes.
const WhatsNew = lazy(() =>
  import('./pages/WhatsNew').then((m) => ({ default: m.WhatsNew }))
)
const GetStarted = lazy(() =>
  import('./pages/GetStarted').then((m) => ({ default: m.GetStarted }))
)
const Welcome = lazy(() =>
  import('./pages/Welcome').then((m) => ({ default: m.Welcome }))
)
const AiOnboarding = lazy(() =>
  import('./pages/AiOnboarding').then((m) => ({ default: m.AiOnboarding }))
)
const SettingsOverviewPage = lazy(() =>
  import('./components/settings/SettingsOverviewPage').then((m) => ({
    default: m.SettingsOverviewPage,
  }))
)
const Projects = lazy(() =>
  import('./pages/Projects').then((m) => ({ default: m.Projects }))
)
const ConnectGroupRepository = lazy(() =>
  import('./pages/ConnectGroupRepository').then((m) => ({
    default: m.ConnectGroupRepository,
  }))
)
const ProjectGroupDetail = lazy(() =>
  import('./pages/ProjectGroupDetail').then((m) => ({
    default: m.ProjectGroupDetail,
  }))
)
const Revenue = lazy(() =>
  import('./pages/Revenue').then((m) => ({ default: m.Revenue }))
)
const StatusPages = lazy(() =>
  import('./pages/StatusPages').then((m) => ({ default: m.StatusPages }))
)
const NewStatusPagePage = lazy(() =>
  import('./pages/StatusPages').then((m) => ({ default: m.NewStatusPagePage }))
)
const StatusPageDetailPage = lazy(() =>
  import('./pages/StatusPages').then((m) => ({
    default: m.StatusPageDetailPage,
  }))
)
const Sandboxes = lazy(() => import('./pages/Sandboxes'))
const WorkspaceDetail = lazy(() => import('./pages/WorkspaceDetail'))
const SandboxDetail = lazy(() => import('./pages/SandboxDetail'))
const AccessSessionCreatePage = lazy(
  () => import('./pages/AccessSessionCreatePage')
)
const AccessSessionDetailPage = lazy(
  () => import('./pages/AccessSessionDetailPage')
)
const AccessBundleDetailPage = lazy(
  () => import('./pages/AccessBundleDetailPage')
)
const AccessBundlePage = lazy(() => import('./pages/AccessBundlePage'))
const VaultDetailPage = lazy(() => import('./pages/VaultDetailPage'))
const AgentKeyIssuePage = lazy(() => import('./pages/AgentKeyIssuePage'))
const VaultPage = lazy(() => import('./pages/VaultPage'))
const AccessServicePage = lazy(() => import('./pages/AccessServicePage'))
const Storage = lazy(() =>
  import('./pages/Storage').then((m) => ({ default: m.Storage }))
)
const CreateService = lazy(() =>
  import('./pages/CreateServiceNew').then((m) => ({ default: m.CreateService }))
)
const ImportService = lazy(() =>
  import('./pages/ImportService').then((m) => ({ default: m.ImportService }))
)
const ServiceDetail = lazy(() =>
  import('./pages/ServiceDetail').then((m) => ({ default: m.ServiceDetail }))
)
const ServiceMonitoring = lazy(() =>
  import('./pages/ServiceMonitoring').then((m) => ({
    default: m.ServiceMonitoring,
  }))
)
const ServiceDataBrowser = lazy(() =>
  import('./pages/ServiceDataBrowser').then((m) => ({
    default: m.ServiceDataBrowser,
  }))
)
const ServiceLogs = lazy(() =>
  import('./pages/ServiceLogs').then((m) => ({
    default: m.ServiceLogs,
  }))
)
const ServiceQueryPerformance = lazy(() =>
  import('./pages/ServiceQueryPerformance').then((m) => ({
    default: m.ServiceQueryPerformance,
  }))
)
const ServiceRestore = lazy(() =>
  import('./pages/ServiceRestore').then((m) => ({
    default: m.ServiceRestore,
  }))
)
const ServiceDataImport = lazy(() =>
  import('./pages/ServiceDataImport').then((m) => ({
    default: m.ServiceDataImport,
  }))
)
const ServiceDataImportRun = lazy(() =>
  import('./pages/ServiceDataImportRun').then((m) => ({
    default: m.ServiceDataImportRun,
  }))
)
const MajorUpgradeDetail = lazy(() =>
  import('./pages/MajorUpgradeDetail').then((m) => ({
    default: m.MajorUpgradeDetail,
  }))
)
const AddClusterMember = lazy(() =>
  import('./pages/AddClusterMember').then((m) => ({
    default: m.AddClusterMember,
  }))
)
const Users = lazy(() =>
  import('./pages/Users').then((m) => ({ default: m.Users }))
)
const CreateUser = lazy(() =>
  import('./pages/CreateUser').then((m) => ({ default: m.CreateUser }))
)
const UserDetail = lazy(() =>
  import('./pages/UserDetail').then((m) => ({ default: m.UserDetail }))
)
const Teams = lazy(() =>
  import('./pages/Teams').then((m) => ({ default: m.Teams }))
)
const TeamDetail = lazy(() =>
  import('./pages/TeamDetail').then((m) => ({ default: m.TeamDetail }))
)
const CustomRoutes = lazy(() =>
  import('./pages/Routes').then((m) => ({ default: m.Routes }))
)
const AddRoute = lazy(() =>
  import('./pages/AddRoute').then((m) => ({ default: m.AddRoute }))
)
const GitSources = lazy(() =>
  import('./pages/GitSources').then((m) => ({ default: m.GitSources }))
)
const AddGitProvider = lazy(() =>
  import('./pages/AddGitProvider').then((m) => ({ default: m.AddGitProvider }))
)
const GitProviderDetail = lazy(() => import('./pages/GitProviderDetail'))
const GitConnectionDetail = lazy(() => import('./pages/GitConnectionDetail'))
const DnsProviders = lazy(() =>
  import('./pages/DnsProviders').then((m) => ({ default: m.DnsProviders }))
)
const AddDnsProvider = lazy(() =>
  import('./pages/AddDnsProvider').then((m) => ({ default: m.AddDnsProvider }))
)
const DnsProviderDetail = lazy(() => import('./pages/DnsProviderDetail'))
const DeliveryProfiles = lazy(() => import('./pages/DeliveryProfiles'))
const DeliveryProfileDetail = lazy(
  () => import('./pages/DeliveryProfileDetail')
)
const Domains = lazy(() =>
  import('./pages/Domains').then((m) => ({ default: m.Domains }))
)
const AddDomain = lazy(() =>
  import('./pages/AddDomain').then((m) => ({ default: m.AddDomain }))
)
const DomainDetail = lazy(() =>
  import('./pages/DomainDetail').then((m) => ({ default: m.DomainDetail }))
)
const TunnelDomainDetail = lazy(() =>
  import('./pages/TunnelDomainDetail').then((m) => ({
    default: m.TunnelDomainDetail,
  }))
)
const Certificates = lazy(() =>
  import('./pages/Certificates').then((m) => ({ default: m.Certificates }))
)
const ProjectWorkflowKeys = lazy(() =>
  import('./pages/workflows/ProjectWorkflowKeys').then((m) => ({
    default: m.ProjectWorkflowKeys,
  }))
)
const WorkflowSettings = lazy(() =>
  import('./pages/workflows/WorkflowSettings').then((m) => ({
    default: m.WorkflowSettings,
  }))
)
const WorkflowGrants = lazy(() =>
  import('./pages/workflows/WorkflowGrants').then((m) => ({
    default: m.WorkflowGrants,
  }))
)
const AllWorkflows = lazy(() =>
  import('./pages/workflows/AllWorkflows').then((m) => ({
    default: m.AllWorkflows,
  }))
)
const WorkflowDetail = lazy(() =>
  import('./pages/workflows/WorkflowDetail').then((m) => ({
    default: m.WorkflowDetail,
  }))
)
const WorkflowRunDetail = lazy(() =>
  import('./pages/workflows/WorkflowRunDetail').then((m) => ({
    default: m.WorkflowRunDetail,
  }))
)
const Backups = lazy(() =>
  import('./pages/Backups').then((m) => ({ default: m.Backups }))
)
const S3SourceDetail = lazy(() =>
  import('./pages/S3SourceDetail').then((m) => ({ default: m.S3SourceDetail }))
)
const BackupDetail = lazy(() =>
  import('./pages/BackupDetail').then((m) => ({ default: m.BackupDetail }))
)
const CreateS3Source = lazy(() =>
  import('./pages/CreateS3Source').then((m) => ({ default: m.CreateS3Source }))
)
const CreateBackupSchedule = lazy(() =>
  import('./pages/CreateBackupSchedule').then((m) => ({
    default: m.CreateBackupSchedule,
  }))
)
const EditBackupSchedule = lazy(() =>
  import('./pages/EditBackupSchedule').then((m) => ({
    default: m.EditBackupSchedule,
  }))
)
const ScheduleDetail = lazy(() =>
  import('./pages/ScheduleDetail').then((m) => ({ default: m.ScheduleDetail }))
)
const ScheduleRunDetail = lazy(() =>
  import('./pages/ScheduleRunDetail').then((m) => ({
    default: m.ScheduleRunDetail,
  }))
)
const NewProject = lazy(() =>
  import('./pages/NewProject').then((m) => ({ default: m.NewProject }))
)
const ImportProject = lazy(() =>
  import('./pages/ImportProject').then((m) => ({ default: m.ImportProject }))
)
const Import = lazy(() => import('./pages/Import'))
const ProjectDetail = lazy(() => {
  // The page inside the service downloads beside its frame, not after it. The
  // router has already changed the address by the time this runs.
  void projectPageFor(window.location.pathname)?.preload()
  return import('./pages/ProjectDetail').then((m) => ({
    default: m.ProjectDetail,
  }))
})
// Opened by its address: start now rather than once the session is checked. A
// host may import this module on its server, where there is no address.
if (typeof window !== 'undefined' && projectPageFor(window.location.pathname)) {
  void ProjectDetail.preload()
}
const Settings = lazy(() =>
  import('./pages/Settings').then((m) => ({ default: m.Settings }))
)
const Notifications = lazy(() =>
  import('./pages/Notifications').then((m) => ({ default: m.Notifications }))
)
const Email = lazy(() =>
  import('./pages/Email').then((m) => ({ default: m.Email }))
)
const EmailDetail = lazy(() =>
  import('./pages/EmailDetail').then((m) => ({ default: m.EmailDetail }))
)
const EmailDomainDetail = lazy(() =>
  import('./pages/EmailDomainDetail').then((m) => ({
    default: m.EmailDomainDetail,
  }))
)
const EmailProviderDetail = lazy(() =>
  import('./pages/EmailProviderDetail').then((m) => ({
    default: m.EmailProviderDetail,
  }))
)
const AddEmailProvider = lazy(() =>
  import('./pages/AddEmailProvider').then((m) => ({
    default: m.AddEmailProvider,
  }))
)
const EmailDomainNew = lazy(() =>
  import('./pages/EmailDomainNew').then((m) => ({
    default: m.EmailDomainNew,
  }))
)
const AuditLogs = lazy(() =>
  import('./pages/AuditLogs').then((m) => ({ default: m.AuditLogs }))
)
const CliLogin = lazy(() =>
  import('./pages/CliLogin').then((m) => ({ default: m.CliLogin }))
)
const IngressLogin = lazy(() =>
  import('./pages/IngressLogin').then((m) => ({ default: m.IngressLogin }))
)
const ProxyLogs = lazy(() => import('./pages/ProxyLogs'))
const ProxyMetrics = lazy(() => import('./pages/ProxyMetrics'))
const ProxyLogDetail = lazy(() => import('./pages/ProxyLogDetail'))
const IpGeolocationDetail = lazy(() => import('./pages/IpGeolocationDetail'))
const CrossProjectTraceDetail = lazy(
  () => import('./pages/CrossProjectTraceDetail')
)
const ApiKeys = lazy(() => import('./pages/ApiKeys'))
const ApiKeyCreate = lazy(() => import('./pages/ApiKeyCreate'))
const ApiKeyEdit = lazy(() => import('./pages/ApiKeyEdit'))
const ApiKeyDetail = lazy(() => import('./pages/ApiKeyDetail'))
const MfaVerify = lazy(() =>
  import('./pages/MfaVerify').then((m) => ({ default: m.MfaVerify }))
)
const ForgotPassword = lazy(() =>
  import('./pages/ForgotPassword').then((m) => ({ default: m.ForgotPassword }))
)
const ResetPassword = lazy(() =>
  import('./pages/ResetPassword').then((m) => ({ default: m.ResetPassword }))
)
const RequiredPasswordChange = lazy(() =>
  import('./pages/RequiredPasswordChange').then((m) => ({
    default: m.RequiredPasswordChange,
  }))
)
const GlobalAnalytics = lazy(
  () => import('./pages/observability/GlobalAnalytics')
)
const GlobalTraces = lazy(() => import('./pages/observability/GlobalTraces'))
const GlobalLogs = lazy(() => import('./pages/observability/GlobalLogs'))
const GlobalErrors = lazy(() => import('./pages/observability/GlobalErrors'))
const NotFound = lazy(() => import('./components/global/NotFound'))

// Settings sub-pages
const DockerRegistryPage = lazy(() =>
  import('./pages/settings/DockerRegistryPage').then((m) => ({
    default: m.DockerRegistryPage,
  }))
)
const CloudSettingsPage = lazy(() =>
  import('./pages/settings/CloudSettingsPage').then((m) => ({
    default: m.CloudSettingsPage,
  }))
)
const ConsoleAreasPage = lazy(() =>
  import('./pages/settings/ConsoleAreasPage').then((m) => ({
    default: m.ConsoleAreasPage,
  }))
)
const VersionPage = lazy(() =>
  import('./pages/settings/VersionPage').then((m) => ({
    default: m.VersionPage,
  }))
)
const SecurityPage = lazy(() =>
  import('./pages/settings/SecurityPage').then((m) => ({
    default: m.SecurityPage,
  }))
)
const ShieldProposalsPage = lazy(() =>
  import('./pages/settings/ShieldProposalsPage').then((m) => ({
    default: m.ShieldProposalsPage,
  }))
)
const ApprovalRequestsPage = lazy(() =>
  import('./pages/settings/ApprovalRequestsPage').then((m) => ({
    default: m.ApprovalRequestsPage,
  }))
)
const ApprovalSettingsPage = lazy(() =>
  import('./pages/settings/ApprovalSettingsPage').then((m) => ({
    default: m.ApprovalSettingsPage,
  }))
)
const RateLimitingPage = lazy(() =>
  import('./pages/settings/RateLimitingPage').then((m) => ({
    default: m.RateLimitingPage,
  }))
)
const RequestTimeoutsPage = lazy(() =>
  import('./pages/settings/RequestTimeoutsPage').then((m) => ({
    default: m.RequestTimeoutsPage,
  }))
)
const ServiceHealthchecksPage = lazy(() =>
  import('./pages/settings/ServiceHealthchecksPage').then((m) => ({
    default: m.ServiceHealthchecksPage,
  }))
)
const OnDemandTlsPage = lazy(() =>
  import('./pages/settings/OnDemandTlsPage').then((m) => ({
    default: m.OnDemandTlsPage,
  }))
)
const VaultAgentProxyPage = lazy(() =>
  import('./pages/settings/VaultAgentProxyPage').then((m) => ({
    default: m.VaultAgentProxyPage,
  }))
)
const DiskMonitoringPage = lazy(() =>
  import('./pages/settings/DiskMonitoringPage').then((m) => ({
    default: m.DiskMonitoringPage,
  }))
)
const BuildLimitsPage = lazy(() =>
  import('./pages/settings/BuildLimitsPage').then((m) => ({
    default: m.BuildLimitsPage,
  }))
)
const MetricsMonitoringPage = lazy(() =>
  import('./pages/settings/MonitoringSettingsPage').then((m) => ({
    default: m.MonitoringSettingsPage,
  }))
)
const AuthSettingsPage = lazy(() =>
  import('./pages/settings/AuthSettingsPage').then((m) => ({
    default: m.AuthSettingsPage,
  }))
)
const CreateOidcProviderPage = lazy(() =>
  import('./pages/settings/CreateOidcProviderPage').then((m) => ({
    default: m.CreateOidcProviderPage,
  }))
)
const OidcProviderDetailPage = lazy(() =>
  import('./pages/settings/OidcProviderDetailPage').then((m) => ({
    default: m.OidcProviderDetailPage,
  }))
)
const AddPluginPage = lazy(() =>
  import('./pages/settings/AddPluginPage').then((m) => ({
    default: m.AddPluginPage,
  }))
)
const PluginPermissionsPage = lazy(() =>
  import('./pages/settings/PluginPermissionsPage').then((m) => ({
    default: m.PluginPermissionsPage,
  }))
)
const PluginConnectPage = lazy(() =>
  import('./pages/settings/PluginConnectPage').then((m) => ({
    default: m.PluginConnectPage,
  }))
)
const PluginUpdatePage = lazy(() =>
  import('./pages/settings/PluginUpdatePage').then((m) => ({
    default: m.PluginUpdatePage,
  }))
)
const PluginsPage = lazy(() =>
  import('./pages/settings/PluginsPage').then((m) => ({
    default: m.PluginsPage,
  }))
)
const NodesPage = lazy(() =>
  import('./pages/settings/NodesPage').then((m) => ({
    default: m.NodesPage,
  }))
)
const McpServerPage = lazy(() =>
  import('./pages/settings/McpServerPage').then((m) => ({
    default: m.McpServerPage,
  }))
)
const OutboundConnectionsPage = lazy(() =>
  import('./pages/settings/OutboundConnectionsPage').then((m) => ({
    default: m.OutboundConnectionsPage,
  }))
)
const TelemetrySettingsPage = lazy(() =>
  import('./pages/settings/TelemetrySettingsPage').then((m) => ({
    default: m.TelemetrySettingsPage,
  }))
)
const DnsPage = lazy(() =>
  import('./pages/settings/DnsPage').then((m) => ({
    default: m.DnsPage,
  }))
)
const NetworkPolicyPage = lazy(() =>
  import('./pages/settings/NetworkPolicyPage').then((m) => ({
    default: m.NetworkPolicyPage,
  }))
)
const IngressSetupPage = lazy(() =>
  import('./pages/settings/IngressSetupPage').then((m) => ({
    default: m.IngressSetupPage,
  }))
)
const NodeDetailPage = lazy(() =>
  import('./pages/settings/NodesPage').then((m) => ({
    default: m.NodeDetailPage,
  }))
)
const AiGateway = lazy(() =>
  import('./pages/AiGateway').then((m) => ({
    default: m.AiGatewayPage,
  }))
)
const AiGatewayLimitsPage = lazy(() =>
  import('./pages/AiGatewayLimitsPage').then((m) => ({
    default: m.AiGatewayLimitsPage,
  }))
)
const AiGatewayUsagePage = lazy(() =>
  import('./pages/AiGatewayUsagePage').then((m) => ({
    default: m.AiGatewayUsagePage,
  }))
)
const AiGatewayModelsPage = lazy(() =>
  import('./pages/AiGatewayModelsPage').then((m) => ({
    default: m.AiGatewayModelsPage,
  }))
)
const AiGatewayActivityPage = lazy(() =>
  import('./pages/AiGatewayActivityPage').then((m) => ({
    default: m.AiGatewayActivityPage,
  }))
)

const AiChat = lazy(() =>
  import('./pages/AiChat').then((m) => ({
    default: m.AiChat,
  }))
)
const SandboxSettingsPage = lazy(() =>
  import('./pages/sandbox-settings/SandboxSettingsPage').then((m) => ({
    default: m.SandboxSettingsPage,
  }))
)
const AutofixCredentialsList = lazy(() =>
  import('./pages/agent-sandbox/AgentSandboxProvidersList').then((m) => ({
    default: m.AgentSandboxProvidersList,
  }))
)
const AutofixCredentialDetail = lazy(() =>
  import('./pages/agent-sandbox/AgentSandboxProviderDetail').then((m) => ({
    default: m.AgentSandboxProviderDetail,
  }))
)
const ErrorIngestStatusPage = lazy(() =>
  import('./pages/settings/ErrorIngestStatusPage').then((m) => ({
    default: m.ErrorIngestStatusPage,
  }))
)
const OtelPipelineStatusPage = lazy(() =>
  import('./pages/settings/OtelPipelineStatusPage').then((m) => ({
    default: m.OtelPipelineStatusPage,
  }))
)
const TraefikDiscoveryPage = lazy(() =>
  import('./pages/settings/TraefikDiscoveryPage').then((m) => ({
    default: m.TraefikDiscoveryPage,
  }))
)

// Full app routes with sidebar
/**
 * The page a route renders: lazily loaded, and under its area's tab strip
 * when the area has several pages.
 */
function RoutedPage({ children }: { children: ReactNode }) {
  return (
    <Suspense fallback={<PageSkeleton />}>
      <ServerAreaChrome>{children}</ServerAreaChrome>
    </Suspense>
  )
}

const FullAppRoutes = () => {
  const { routes: extraRoutes } = useConsoleExtensions()
  // The assistant is a page like any other: same sidebar, header and
  // banners. Only its content box differs: the conversation fills what is
  // left exactly and scrolls inside itself, so the composer stays in view.
  const { pathname } = useLocation()
  const chatPage = pathname === ASSISTANT_URL
  // A plugin's page fills the same box, edge to edge: see `fillsContentBox`.
  const fillsBox = fillsContentBox(pathname)
  // On a phone the keyboard must not push the header off screen.
  useVisualViewportFit(chatPage)
  // A link to a setting lands on that setting, on every page.
  useScrollToLinkedSection()
  // The release running when a browser first opens the console is not news;
  // only a later upgrade marks "What's new" unread.
  useWhatsNewBaseline()

  // Lock the document to the viewport while the app shell is mounted. The shell
  // is a fixed-height (`dvh`) layout whose content scrolls in inner containers,
  // so the document itself must not scroll — otherwise dragging on the header
  // (outside any inner scroller) rubber-bands / scrolls the whole page on
  // mobile. Scoped to the shell so standalone pages (login, errors) keep normal
  // full-page scrolling; restored on unmount.
  useEffect(() => {
    const body = document.body.style
    const html = document.documentElement.style
    const prev = {
      bodyOverflow: body.overflow,
      bodyOverscroll: body.overscrollBehavior,
      htmlOverscroll: html.overscrollBehavior,
    }
    body.overflow = 'hidden'
    body.overscrollBehavior = 'none'
    html.overscrollBehavior = 'none'
    return () => {
      body.overflow = prev.bodyOverflow
      body.overscrollBehavior = prev.bodyOverscroll
      html.overscrollBehavior = prev.htmlOverscroll
    }
  }, [])

  return (
    <BreadcrumbProvider>
      <AiAssistantProvider>
        <AutofixOnboardingProvider>
          <SidebarProvider>
            {/* Wrap sidebar with independent error boundary */}
            <ErrorBoundary
              fallback={(error, _errorInfo, resetError) => (
                <CompactErrorFallback
                  error={error}
                  resetError={resetError}
                  componentName="Sidebar"
                />
              )}
              onError={(error, errorInfo) => {
                console.error('[App] Sidebar error caught by boundary:', error)
                console.error(
                  '[App] Component stack:',
                  errorInfo.componentStack
                )
              }}
            >
              <AppSidebar />
            </ErrorBoundary>
            <SidebarInset
              className={
                chatPage
                  ? 'max-md:fixed max-md:inset-x-0 max-md:top-[var(--app-top,0px)] max-md:h-[var(--app-height,100dvh)]'
                  : undefined
              }
            >
              {/* Each banner has its own boundary: one that throws hides
              itself, and the page under it stays usable. */}
              {/* The server's key does not open the stored secrets. */}
              <BannerBoundary name="EncryptionKeyBanner">
                <EncryptionKeyBanner />
              </BannerBoundary>
              {/* App-wide disk-space banner — sits above the header inside the
              content column (to the right of the fixed sidebar, so it's never
              clipped by it), full content width, on every page. */}
              <BannerBoundary name="DiskSpaceAlert">
                <DiskSpaceAlert />
              </BannerBoundary>
              {/* App-wide "newer release published" banner — informational, per-
              version dismissible, links the upgrade docs. */}
              <BannerBoundary name="UpdateAvailableBanner">
                <UpdateAvailableBanner />
              </BannerBoundary>
              <BannerBoundary name="AiHarnessPendingBanner">
                <AiHarnessPendingBanner />
              </BannerBoundary>
              {/* Docker Compose CLI too old/missing for Compose deployments. */}
              <BannerBoundary name="ComposeVersionAlert">
                <ComposeVersionAlert />
              </BannerBoundary>
              {/* HTTPS for environment URLs needs a Let's Encrypt contact; asks
              for it inline while on-demand TLS is on and nothing else blocks. */}
              <BannerBoundary name="AcmeContactEmailBanner">
                <AcmeContactEmailBanner />
              </BannerBoundary>
              {/* Password reset and verification mail need an email provider
              an administrator marked; shown to administrators until then. */}
              <BannerBoundary name="AccountEmailSetupBanner">
                <AccountEmailSetupBanner />
              </BannerBoundary>
              {/* What Temps changed on uploaded images after an upgrade. */}
              <BannerBoundary name="UploadedImageNamesBanner">
                <UploadedImageNamesBanner />
              </BannerBoundary>
              {/* A plugin's rule is set and the plugin is not running. */}
              <BannerBoundary name="UnenforcedRulesBanner">
                <UnenforcedRulesBanner />
              </BannerBoundary>
              {/* No allowlist limits who can open the console. */}
              <BannerBoundary name="ConsoleOpenBanner">
                <ConsoleOpenBanner />
              </BannerBoundary>
              {/* Deployed containers cannot reach this instance: their API
              calls, telemetry and error reports are being lost. */}
              <BannerBoundary name="ControlPlaneReachBanner">
                <ControlPlaneReachBanner />
              </BannerBoundary>
              {/* Wrap header with independent error boundary */}
              <ErrorBoundary
                fallback={(error, _errorInfo, resetError) => (
                  <CompactErrorFallback
                    error={error}
                    resetError={resetError}
                    componentName="Header"
                    minimal
                  />
                )}
                onError={(error, errorInfo) => {
                  console.error('[App] Header error caught by boundary:', error)
                  console.error(
                    '[App] Component stack:',
                    errorInfo.componentStack
                  )
                }}
              >
                <Header />
              </ErrorBoundary>
              {/* Wrap page content with error boundary */}
              <ErrorBoundary
                fallback={(error, errorInfo, resetError) => (
                  <ErrorFallback
                    error={error}
                    errorInfo={errorInfo}
                    resetError={resetError}
                  />
                )}
                onError={(error, errorInfo) => {
                  console.error('[App] Page error caught by boundary:', error)
                  console.error(
                    '[App] Component stack:',
                    errorInfo.componentStack
                  )
                }}
              >
                {/* `flex-1 min-h-0`, not `h-full`. `SidebarInset` is a
                    fixed-height (`h-dvh`) flex column holding the banners,
                    the header and this; `h-full` resolved to the whole
                    viewport height rather than what is left after them, so
                    with a banner showing this box hung past the bottom of
                    the screen. Anything sized to 100% of it — a plugin
                    iframe, say — lost its last rows off-screen. */}
                <div
                  data-console-scroll
                  className={
                    fillsBox
                      ? 'flex-1 min-h-0 overflow-hidden flex flex-col'
                      : 'flex-1 min-h-0 overflow-y-auto py-2 px-0 sm:p-4'
                  }
                >
                  {/* The chat (and a plugin's page) fills this box exactly, so a banner
                      gets its own row and the page the rest: stacked in a
                      plain block, the banner pushed the chat's input off the
                      bottom of the screen. Elsewhere the wrapper is
                      `contents`, leaving the scrolling pages as they were. */}
                  <RouteQueryFailureBanner
                    className={
                      fillsBox ? 'shrink-0 px-2 pt-2 pb-0 sm:px-2' : undefined
                    }
                  />
                  <div className={fillsBox ? 'min-h-0 flex-1' : 'contents'}>
                    <RoutedPage>
                      <Routes>
                        {extraRoutes?.map((r) => (
                          <Route
                            key={r.path}
                            path={r.path}
                            element={r.element}
                          />
                        ))}
                        <Route
                          path="/"
                          element={<RedirectWithQuery to="/projects" />}
                        />
                        <Route
                          path="/dashboard"
                          element={<RedirectWithQuery to="/projects" />}
                        />
                        <Route path="/account" element={<Account />} />
                        <Route path="/setup" element={<Setup />} />
                        <Route path={WHATS_NEW_URL} element={<WhatsNew />} />
                        <Route path="/get-started" element={<GetStarted />} />
                        <Route path="/welcome" element={<Welcome />} />
                        <Route path="/setup/ai" element={<AiOnboarding />} />
                        {/* The former catch-all index: each of its pages
                    now has a home under a parent of the sidebar. */}
                        <Route
                          path="/tools"
                          element={<RedirectWithQuery to="/projects" />}
                        />
                        <Route path="/projects" element={<Projects />} />
                        <Route
                          path="/p/:slug/*"
                          element={<ProjectGroupDetail />}
                        />
                        <Route
                          path="/p/:slug/repository"
                          element={<ConnectGroupRepository />}
                        />
                        <Route
                          path="/drop"
                          element={
                            <RedirectWithQuery to="/projects/new?source=drop" />
                          }
                        />
                        <Route path="/revenue" element={<Revenue />} />
                        <Route path="/status-pages" element={<StatusPages />} />
                        <Route
                          path="/status-pages/new"
                          element={<NewStatusPagePage />}
                        />
                        <Route
                          path="/status-pages/:statusPageId"
                          element={<StatusPageDetailPage />}
                        />
                        <Route
                          path="/access-services/new"
                          element={<AccessServicePage />}
                        />
                        <Route
                          path="/access-services/:serviceId/edit"
                          element={<AccessServicePage />}
                        />
                        <Route
                          path="/vault/vaults/:vaultId/bundles/new"
                          element={<AccessBundlePage />}
                        />
                        <Route
                          path="/vault/vaults/:vaultId/agent-keys/new"
                          element={<AgentKeyIssuePage />}
                        />
                        <Route
                          path="/vault/vaults/:vaultId/bundles/:bundleId/edit"
                          element={<AccessBundlePage />}
                        />
                        <Route
                          path="/vault/vaults/:vaultId/bundles/:bundleId/sessions/new"
                          element={<AccessSessionCreatePage />}
                        />
                        <Route
                          path="/vault/vaults/:vaultId/sessions/:sessionId"
                          element={<AccessSessionDetailPage />}
                        />
                        <Route
                          path="/vault/vaults/:vaultId/bundles/:bundleId"
                          element={<AccessBundleDetailPage />}
                        />
                        <Route
                          path="/projects/:projectId/access-services/new"
                          element={<AccessServicePage />}
                        />
                        <Route
                          path="/projects/:projectId/access-services/:serviceId/edit"
                          element={<AccessServicePage />}
                        />
                        <Route
                          path="/vault/projects/:projectId/vaults/:vaultId/bundles/new"
                          element={<AccessBundlePage />}
                        />
                        <Route
                          path="/vault/projects/:projectId/vaults/:vaultId/bundles/:bundleId/edit"
                          element={<AccessBundlePage />}
                        />
                        <Route
                          path="/vault/projects/:projectId/vaults/:vaultId/bundles/:bundleId/sessions/new"
                          element={<AccessSessionCreatePage />}
                        />
                        <Route
                          path="/vault/projects/:projectId/vaults/:vaultId/sessions/:sessionId"
                          element={<AccessSessionDetailPage />}
                        />
                        <Route
                          path="/vault/projects/:projectId/vaults/:vaultId/bundles/:bundleId"
                          element={<AccessBundleDetailPage />}
                        />
                        <Route
                          path="/vault/projects/:projectId/vaults/:vaultId"
                          element={<VaultDetailPage />}
                        />
                        <Route path="/vault" element={<VaultPage />} />
                        <Route
                          path="/vault/vaults/:vaultId"
                          element={<VaultDetailPage />}
                        />
                        <Route
                          path="/vault/projects/:projectId"
                          element={<VaultPage />}
                        />
                        <Route path="/sandboxes" element={<Sandboxes />} />
                        <Route
                          path="/workspaces"
                          element={<RedirectWithQuery to="/sandboxes" />}
                        />
                        <Route
                          path="/workspaces/:workspaceId"
                          element={<WorkspaceDetail />}
                        />
                        {/* One route for every tab, so switching tabs keeps
                            the page (and each tab's unsaved edits) mounted. */}
                        <Route
                          path="/sandboxes/settings/*"
                          element={<SandboxSettingsPage />}
                        />
                        <Route
                          path="/sandboxes/:sandboxId"
                          element={<SandboxDetail />}
                        />
                        <Route path="/monitoring/server" element={<Server />} />
                        <Route path="/monitoring" element={<Monitoring />}>
                          <Route
                            index
                            element={<RedirectWithQuery to="alarms" />}
                          />
                          <Route
                            path="resources"
                            element={<RedirectWithQuery to="/proxy" />}
                          />
                          <Route
                            path="providers/add"
                            element={
                              <RedirectWithQuery to="/settings/notifications/new" />
                            }
                          />
                          {/* Same page as Settings › Notifications › provider. */}
                          <Route
                            path="providers/edit/:id"
                            element={
                              <RedirectWithQuery to="/settings/notifications/:id" />
                            }
                          />
                          <Route
                            path=":section"
                            element={<MonitoringSettings />}
                          />
                        </Route>
                        <Route
                          path="/alarms"
                          element={
                            <RedirectWithQuery to="/monitoring/alarms" />
                          }
                        />
                        {/* Observe section */}
                        <Route
                          path="/analytics"
                          element={<GlobalAnalytics />}
                        />
                        <Route path="/traces" element={<GlobalTraces />} />
                        <Route path="/logs" element={<GlobalLogs />} />
                        <Route path="/errors" element={<GlobalErrors />} />

                        {/* ADR-027 Phase 2: global cross-project unified trace waterfall */}
                        <Route
                          path="/traces/global/:traceId"
                          element={<CrossProjectTraceDetail />}
                        />
                        <Route path="/proxy" element={<ProxyMetrics />} />
                        <Route path="/proxy-logs" element={<ProxyLogs />} />
                        <Route
                          path="/proxy-logs/:id"
                          element={<ProxyLogDetail />}
                        />
                        <Route path="/audit-logs" element={<AuditLogs />} />
                        {/* CLI device-authorization approval surface. The route
                    sits inside the protected layout so unauthenticated
                    visitors get bounced through /login and the
                    captureReturnTo() infrastructure brings them back. */}
                        <Route path="/cli-login" element={<CliLogin />} />
                        {/* Temps login hand-off for environments that require
                    it (ADR-055 §11); protected for the same reason. */}
                        <Route
                          path="/ingress/login"
                          element={<IngressLogin />}
                        />
                        <Route
                          path="/cli-login/:userCode"
                          element={<CliLogin />}
                        />
                        {/* Settings drill-down: only items NOT surfaced at the
                    main sidebar root live here. Top-level resources
                    (domains, storage, email, AI, source providers,
                    backups) moved out so they don't trigger the
                    settings sidebar swap. */}
                        <Route path="/settings" element={<SettingsLayout />}>
                          <Route index element={<Settings />} />
                          <Route
                            path="overview"
                            element={<SettingsOverviewPage />}
                          />
                          <Route
                            path="notifications"
                            element={<Notifications />}
                          />
                          <Route
                            path="notifications/new"
                            element={<AddNotificationProvider />}
                          />
                          <Route
                            path="notifications/routes/new"
                            element={<NotificationRouteForm />}
                          />
                          <Route
                            path="notifications/routes/:id"
                            element={<NotificationRouteForm />}
                          />
                          <Route
                            path="notifications/:id"
                            element={<EditNotificationProvider />}
                          />
                          <Route path="users" element={<Users />} />
                          <Route path="users/new" element={<CreateUser />} />
                          <Route
                            path="users/:userId"
                            element={<UserDetail />}
                          />
                          {/* Teams sit under /settings alongside Users and API Keys:
                      the sidebar lists them together, and a top-level route
                      would drop out of the settings layout on click. */}
                          <Route path="teams" element={<Teams />} />
                          <Route
                            path="teams/:teamId"
                            element={<TeamDetail />}
                          />
                          <Route path="auth" element={<AuthSettingsPage />} />
                          <Route
                            path="auth/new"
                            element={<CreateOidcProviderPage />}
                          />
                          <Route
                            path="auth/providers/:providerId"
                            element={<OidcProviderDetailPage />}
                          />
                          <Route path="keys" element={<ApiKeys />} />
                          <Route path="keys/new" element={<ApiKeyCreate />} />
                          <Route path="keys/:id" element={<ApiKeyDetail />} />
                          <Route
                            path="keys/:id/edit"
                            element={<ApiKeyEdit />}
                          />
                          <Route
                            path="load-balancer"
                            element={<CustomRoutes />}
                          />
                          <Route
                            path="load-balancer/add"
                            element={<AddRoute />}
                          />
                          <Route
                            path="docker-registry"
                            element={<DockerRegistryPage />}
                          />
                          {/* Security */}
                          <Route path="version" element={<VersionPage />} />
                          <Route
                            path="console"
                            element={<ConsoleAreasPage />}
                          />
                          <Route path="security" element={<SecurityPage />} />
                          <Route
                            path="shield-proposals"
                            element={<ShieldProposalsPage />}
                          />
                          <Route
                            path="approvals"
                            element={<ApprovalRequestsPage />}
                          />
                          <Route
                            path="approvals/settings"
                            element={<ApprovalSettingsPage />}
                          />
                          <Route
                            path="rate-limiting"
                            element={<RateLimitingPage />}
                          />
                          <Route
                            path="disk-monitoring"
                            element={<DiskMonitoringPage />}
                          />
                          <Route
                            path="build-limits"
                            element={<BuildLimitsPage />}
                          />
                          <Route
                            path="request-timeouts"
                            element={<RequestTimeoutsPage />}
                          />
                          <Route
                            path="service-healthchecks"
                            element={<ServiceHealthchecksPage />}
                          />
                          <Route
                            path="on-demand-tls"
                            element={<OnDemandTlsPage />}
                          />
                          <Route
                            path="vault-agent-proxy"
                            element={<VaultAgentProxyPage />}
                          />
                          <Route
                            path="metrics-monitoring"
                            element={<MetricsMonitoringPage />}
                          />
                          <Route path="cloud" element={<CloudSettingsPage />} />
                          <Route
                            path="telemetry"
                            element={<TelemetrySettingsPage />}
                          />
                          <Route
                            path="outbound"
                            element={<OutboundConnectionsPage />}
                          />
                          <Route path="nodes" element={<NodesPage />} />
                          <Route
                            path="nodes/ingress"
                            element={<IngressSetupPage />}
                          />
                          <Route
                            path="nodes/:nodeId"
                            element={<NodeDetailPage />}
                          />
                          <Route
                            path="nodes/:nodeId/:section"
                            element={<NodeDetailPage />}
                          />
                          <Route path="plugins" element={<PluginsPage />} />
                          <Route
                            path="plugins/new"
                            element={<AddPluginPage />}
                          />
                          <Route
                            path="plugins/:name/permissions"
                            element={<PluginPermissionsPage />}
                          />
                          <Route
                            path="plugins/:name/update"
                            element={<PluginUpdatePage />}
                          />
                          <Route
                            path="plugins/:name/connect"
                            element={<PluginConnectPage />}
                          />
                          <Route
                            path="plugins/install"
                            element={
                              <Navigate to="/settings/plugins" replace />
                            }
                          />
                          <Route
                            path="otel-pipeline"
                            element={<OtelPipelineStatusPage />}
                          />
                          <Route
                            path="error-ingest"
                            element={<ErrorIngestStatusPage />}
                          />
                          <Route
                            path="traefik-discovery"
                            element={<TraefikDiscoveryPage />}
                          />
                          <Route path="dns" element={<DnsPage />} />
                          <Route
                            path="network-policy"
                            element={<NetworkPolicyPage />}
                          />
                          <Route
                            path="mcp-server"
                            element={<McpServerPage />}
                          />
                        </Route>
                        {/* Top-level resources surfaced in the main sidebar */}
                        <Route path="/domains" element={<Domains />} />
                        <Route path="/domains/add" element={<AddDomain />} />
                        <Route
                          path="/domains/tunnel/:hostname"
                          element={<TunnelDomainDetail />}
                        />
                        <Route path="/domains/:id" element={<DomainDetail />} />
                        <Route
                          path="/certificates"
                          element={<Certificates />}
                        />
                        <Route path="/storage" element={<Storage />} />
                        <Route
                          path="/storage/create"
                          element={<CreateService />}
                        />
                        <Route
                          path="/storage/import"
                          element={<ImportService />}
                        />
                        <Route
                          path="/storage/:id"
                          element={<ServiceDetail />}
                        />
                        <Route
                          path="/storage/:id/monitoring"
                          element={<ServiceMonitoring />}
                        />
                        <Route
                          path="/storage/:id/browse"
                          element={<ServiceDataBrowser />}
                        />
                        <Route
                          path="/storage/:id/logs"
                          element={<ServiceLogs />}
                        />
                        <Route
                          path="/storage/:id/query-performance"
                          element={<ServiceQueryPerformance />}
                        />
                        <Route
                          path="/storage/:id/restore"
                          element={<ServiceRestore />}
                        />
                        <Route
                          path="/storage/:id/import-data"
                          element={<ServiceDataImport />}
                        />
                        <Route
                          path="/storage/:id/import-data/:runId"
                          element={<ServiceDataImportRun />}
                        />
                        <Route
                          path="/storage/:id/upgrades/:upgradeId"
                          element={<MajorUpgradeDetail />}
                        />
                        <Route
                          path="/storage/:id/members/add"
                          element={<AddClusterMember />}
                        />
                        <Route path="/email" element={<Email />} />
                        <Route
                          path="/email/domains/new"
                          element={<EmailDomainNew />}
                        />
                        <Route
                          path="/email/domains/:id"
                          element={<EmailDomainDetail />}
                        />
                        <Route
                          path="/email/providers/new"
                          element={<AddEmailProvider />}
                        />
                        <Route
                          path="/email/providers/:id"
                          element={<EmailProviderDetail />}
                        />
                        <Route path="/email/:id" element={<EmailDetail />} />
                        <Route path="/ai-gateway" element={<AiGateway />} />
                        <Route
                          path="/ai-gateway/usage"
                          element={<AiGatewayUsagePage />}
                        />
                        <Route
                          path="/ai-gateway/limits"
                          element={<AiGatewayLimitsPage />}
                        />
                        <Route
                          path="/ai-gateway/models"
                          element={<AiGatewayModelsPage />}
                        />
                        <Route
                          path="/ai-gateway/activity"
                          element={<AiGatewayActivityPage />}
                        />
                        {/* Retired AI surfaces: harnesses, the harness
                            workspace, workflows, skills, MCP servers and the
                            gateway setup page. Old links land on the page that
                            replaced them instead of a 404. */}
                        <Route
                          path="/ai-gateway/setup"
                          element={<RedirectWithQuery to="/ai-gateway" />}
                        />
                        <Route path="/chat" element={<AiChat />} />
                        {/* The AI workspace page was retired; old links
                            land on the workspace they named. */}
                        <Route
                          path="/ai-first"
                          element={<RetiredAiWorkspaceRedirect />}
                        />
                        <Route
                          path="/ai-workflows"
                          element={<RedirectWithQuery to="/chat" />}
                        />
                        {/* Autofix's agent credentials. Not in navigation;
                            autofix's setup steps link here. */}
                        <Route
                          path="/agent-sandbox/providers"
                          element={<AutofixCredentialsList />}
                        />
                        <Route
                          path="/agent-sandbox/providers/:id"
                          element={<AutofixCredentialDetail />}
                        />
                        <Route
                          path="/agent-sandbox/sandbox"
                          element={
                            <RedirectWithQuery to="/sandboxes/settings" />
                          }
                        />
                        <Route
                          path="/agent-sandbox/preview"
                          element={
                            <RedirectWithQuery to="/sandboxes/settings/preview" />
                          }
                        />
                        <Route
                          path="/agent-sandbox/*"
                          element={<RedirectWithQuery to="/ai-gateway" />}
                        />
                        <Route
                          path="/skills/*"
                          element={<RedirectWithQuery to="/chat" />}
                        />
                        <Route
                          path="/mcp-servers/*"
                          element={<RedirectWithQuery to="/chat" />}
                        />
                        <Route path="/git-providers" element={<GitSources />} />
                        <Route
                          path="/git-providers/add"
                          element={<AddGitProvider />}
                        />
                        <Route
                          path="/git-providers/:id"
                          element={<GitProviderDetail />}
                        />
                        <Route
                          path="/git-providers/:id/connections/:connectionId"
                          element={<GitConnectionDetail />}
                        />
                        <Route
                          path="/dns-providers"
                          element={<DnsProviders />}
                        />
                        <Route
                          path="/delivery-profiles"
                          element={<DeliveryProfiles />}
                        />
                        <Route
                          path="/delivery-profiles/:id"
                          element={<DeliveryProfileDetail />}
                        />
                        <Route
                          path="/dns-providers/add"
                          element={<AddDnsProvider />}
                        />
                        <Route
                          path="/dns-providers/:id"
                          element={<DnsProviderDetail />}
                        />
                        <Route path="/workflows" element={<AllWorkflows />} />
                        <Route
                          path="/workflows/:projectId/:environmentId"
                          element={<WorkflowDetail />}
                        />
                        <Route
                          path="/workflows/:projectId/keys"
                          element={<ProjectWorkflowKeys />}
                        />
                        <Route
                          path="/workflows/:projectId/:environmentId/settings"
                          element={<WorkflowSettings />}
                        />
                        <Route
                          path="/workflows/:projectId/:environmentId/grants"
                          element={<WorkflowGrants />}
                        />
                        <Route
                          path="/workflows/:projectId/:environmentId/runs/:runId"
                          element={<WorkflowRunDetail />}
                        />
                        <Route path="/backups" element={<Backups />} />
                        <Route
                          path="/backups/s3-sources/new"
                          element={<CreateS3Source />}
                        />
                        <Route
                          path="/backups/s3-sources/:id/schedules/new"
                          element={<CreateBackupSchedule />}
                        />
                        <Route
                          path="/backups/s3-sources/:id/schedules/:scheduleId/edit"
                          element={<EditBackupSchedule />}
                        />
                        <Route
                          path="/backups/schedules/:id"
                          element={<ScheduleDetail />}
                        />
                        <Route
                          path="/backups/schedules/:scheduleId/runs/:runId"
                          element={<ScheduleRunDetail />}
                        />
                        <Route
                          path="/backups/s3-sources/:id/backups/:backupId"
                          element={<BackupDetail />}
                        />
                        <Route
                          path="/backups/s3-sources/:id"
                          element={<S3SourceDetail />}
                        />
                        {/* Backward-compat: old /settings/<resource> links → new top-level */}
                        <Route
                          path="/settings/domains/*"
                          element={<RedirectWithQuery to="/domains" />}
                        />
                        <Route
                          path="/settings/email/*"
                          element={<RedirectWithQuery to="/email" />}
                        />
                        <Route
                          path="/settings/ai-gateway/*"
                          element={<RedirectWithQuery to="/ai-gateway" />}
                        />
                        <Route
                          path="/settings/ai-providers"
                          element={<RedirectWithQuery to="/ai-gateway" />}
                        />
                        <Route
                          path="/settings/agent-sandbox/*"
                          element={<RedirectWithQuery to="/ai-gateway" />}
                        />
                        <Route
                          path="/settings/skills/*"
                          element={<RedirectWithQuery to="/skills" />}
                        />
                        <Route
                          path="/settings/mcp-servers/*"
                          element={<RedirectWithQuery to="/mcp-servers" />}
                        />
                        <Route
                          path="/settings/git-providers/*"
                          element={<RedirectWithQuery to="/git-providers" />}
                        />
                        <Route
                          path="/settings/dns-providers/*"
                          element={<RedirectWithQuery to="/dns-providers" />}
                        />
                        <Route
                          path="/settings/backups/*"
                          element={<RedirectWithQuery to="/backups" />}
                        />
                        {/* Projects */}
                        <Route path="/projects/new" element={<NewProject />} />
                        <Route
                          path="/projects/import-wizard"
                          element={<Import />}
                        />
                        <Route
                          path="/projects/import/:repositoryId"
                          element={<ImportProject />}
                        />
                        <Route
                          path="/projects/:slug/*"
                          element={<ProjectDetail />}
                        />
                        {/* Utility */}
                        <Route
                          path="/ip/:ip"
                          element={<IpGeolocationDetail />}
                        />
                        {/* External plugin routes */}
                        <Route
                          path={PLUGIN_PAGE_ROUTE}
                          element={<PluginPage />}
                        />
                        <Route path="*" element={<NotFound />} />
                      </Routes>
                    </RoutedPage>
                  </div>
                </div>
              </ErrorBoundary>
            </SidebarInset>
            {/* Persistent AI assistant dock (ADR-023): a flex sibling so it pushes
            the layout rather than covering it — stays open and streaming while
            the user navigates the console. */}
            <AiAssistantDock />
            <CommandPalette />
            {/* Shared AI-autofix setup dialog — mounted once so any surface can
            open it via `useAutofixOnboarding()` instead of hiding autofix. */}
            <AutofixOnboardingDialog />
          </SidebarProvider>
        </AutofixOnboardingProvider>
      </AiAssistantProvider>
    </BreadcrumbProvider>
  )
}

const AuthenticatedRoutes = () => {
  return (
    <PlatformAccessProvider>
      <PluginsProvider>
        <FullAppRoutes />
      </PluginsProvider>
    </PlatformAccessProvider>
  )
}

const AppContent = () => {
  return (
    <BrowserRouter>
      <AuthProvider>
        <ProjectsProvider>
          <PresetProvider>
            <Suspense fallback={<AppLoadingScreen />}>
              <Routes>
                {/* Public routes that don't require authentication */}
                <Route path="/mfa-verify" element={<MfaVerify />} />
                <Route path="/forgot-password" element={<ForgotPassword />} />
                {/* Target of the password-reset email link
                    ({base_url}/auth/reset-password?token=...) — see
                    send_password_reset_email in temps-auth. */}
                <Route
                  path="/auth/reset-password"
                  element={<ResetPassword />}
                />
                <Route
                  path="/auth/change-password"
                  element={<RequiredPasswordChange />}
                />

                {/* Protected routes - layout determined by demo mode */}
                <Route
                  path="/sandbox-preview"
                  element={<SandboxPreviewAccess />}
                />
                <Route
                  path="/*"
                  element={
                    <ProtectedLayout>
                      <AuthenticatedRoutes />
                    </ProtectedLayout>
                  }
                />
              </Routes>
            </Suspense>
          </PresetProvider>
        </ProjectsProvider>
      </AuthProvider>
    </BrowserRouter>
  )
}

const queryClient = new QueryClient({
  // Runs for every failed mutation, including those that define their own
  // `onError` (which replaces the default one below). Whoever announces the
  // failure, a handler that also awaits the mutation without a catch must not
  // have it announced a second time by the unhandled-rejection reporter.
  mutationCache: new MutationCache({
    onError: (error) => {
      markErrorReported(error)
      // A change held for a second person (ADR-136) has not failed: it is
      // recorded and runs once another administrator approves it. Announced
      // here, where every mutation passes, so a page with its own `onError`
      // still says so; the default `onError` below stays silent for it.
      if (isApprovalRequired(error)) {
        const held = approvalRequiredToast(error)
        toast.info(held.title, {
          description: held.description,
          duration: 10000,
          action: {
            label: held.actionLabel,
            onClick: () => window.location.assign(held.actionPath),
          },
        })
        void queryClient.invalidateQueries({
          predicate: (query) => isApprovalsQuery(query.queryKey),
        })
      }
    },
  }),
  queryCache: new QueryCache({
    onError: (error, query) => {
      // ProblemDetails response bodies never carry a "status" field -- the
      // Rust Problem type serializes only what was explicitly set via
      // .with_title()/.with_detail()/etc, and status is communicated solely
      // via the HTTP status line (see temps-core's problemdetails::Problem::
      // into_response). The client's error interceptor below copies it onto
      // the thrown body, but errors from hand-written fetchers still lack it,
      // so `title` remains the signal here -- it is exactly what
      // ProtectedLayout keys off of to decide whether to show the login
      // screen, and this handler must agree with it.
      const problem = error as { title?: string } | null
      const isUnauthorized =
        problem?.title === 'Authentication Required' ||
        problem?.title === 'Unauthorized'
      if (!isUnauthorized) return

      // The current-user query already surfaces its own auth error straight
      // to AuthContext (see below). Reacting to it here too would invalidate
      // it, trigger an immediate refetch (it's always mounted), get the same
      // error again, and invalidate again -- a loop that never settles and
      // hammers the API for every logged-out visitor. Only react to an auth
      // error discovered by some *other* query.
      const currentUserKey = getCurrentUserOptions({}).queryKey
      if (JSON.stringify(query.queryKey) === JSON.stringify(currentUserKey)) {
        return
      }

      // An auth error from any other query means the session died
      // mid-session -- e.g. a page like onboarding that reads cached
      // localStorage state and keeps rendering from it even though its own
      // API calls are silently failing. Invalidating the current-user query
      // is what forces its always-mounted observer in AuthContext to
      // refetch immediately, transitioning it into its error state so
      // ProtectedLayout redirects to login.
      //
      // Deliberately NOT sweeping the rest of the cache here (e.g. via
      // queryClient.clear()/removeQueries()): several other queries besides
      // current-user are *also* always mounted app-wide (PresetContext's
      // presets query, ProjectsContext's projects query). Forcibly removing
      // an active query's cache entry makes its observer refetch
      // immediately -- so clearing them from inside this handler makes them
      // fail, re-enter this handler, and get cleared again: an unbounded
      // loop through whichever always-mounted query isn't current-user, the
      // same failure mode the current-user guard above exists to prevent,
      // just one hop removed. Scope the reaction to exactly the one query
      // that actually drives the redirect decision.
      queryClient.invalidateQueries({ queryKey: currentUserKey })
    },
  }),
  defaultOptions: {
    queries: {
      refetchOnWindowFocus: false,
      // A 4xx is deterministic: retrying a 404 or 403 three times only
      // delays the message by ~7s and repeats requests that cannot succeed.
      // Network failures and 5xx keep their retries.
      retry: shouldRetryQuery,
    },
    mutations: {
      // `meta` and `mutationKey` arrive in the fourth argument; the third is
      // the `onMutate` result, which is `undefined` for these mutations.
      onError: (error: unknown, _variables, _onMutateResult, context) => {
        const problemDetails = error as ProblemDetails & {
          extensions?: Record<string, unknown>
        }

        // Sensitive mutations own this response: they open a step-up dialog
        // and retry after verification. A global error toast would be both
        // noisy and misleading because the action has not actually failed.
        const errorCode =
          (problemDetails as ProblemDetails & { error_code?: string })
            .error_code ?? problemDetails.extensions?.error_code
        if (errorCode === 'STEP_UP_REQUIRED') return

        // A held change is announced by the mutation cache above.
        if (isApprovalRequired(problemDetails)) return

        if (problemDetails.title === 'Git Provider Rate Limit') {
          const safeSetupPath = gitProviderSetupPath(problemDetails)
          toast.error(problemDetails.title, {
            description: problemDetails.detail,
            duration: 10000,
            action: safeSetupPath
              ? {
                  label: 'Connect Git',
                  onClick: () => window.location.assign(safeSetupPath),
                }
              : undefined,
          })
          return
        }

        // Nothing can run the work: this installation has no local Docker and
        // no worker node has joined. The raw detail is accurate but leaves the
        // operator to work out what to do, so surface the fix as an action.
        // `window.location` rather than the router: this handler is defined
        // outside the Router, and a worker-node refusal means the current page
        // cannot do anything useful anyway.
        if (errorCode === WORKER_NODE_REQUIRED_ERROR_CODE) {
          const setupPath = sameOriginSetupPath(
            problemSetupPath(problemDetails)
          )
          // Only offer the action to someone who can complete it. The Worker
          // Nodes page needs Settings permissions, so for everyone else the
          // button would land on "Failed to load worker nodes" — say who to
          // ask instead. The capability read is already cached app-wide by
          // the banner; absent (never fetched) means "assume not".
          const canManage = canAddWorkerNode(
            queryClient.getQueryData<NodeCapability>(nodeCapabilityQueryKey)
          )
          const detail = problemDetails.detail || WORKER_NODE_REQUIRED_MESSAGE
          toast.error(WORKER_NODE_REQUIRED_TITLE, {
            description: canManage
              ? detail
              : `${detail} ${WORKER_NODE_ASK_ADMIN_MESSAGE}`,
            action: canManage
              ? {
                  label: 'Add worker node',
                  onClick: () => window.location.assign(setupPath),
                }
              : undefined,
          })
          return
        }

        // Authored title (`meta.errorTitle`) plus the server's reason.
        announceMutationFailure(problemDetails, context)
      },
    },
  },
})
client.setConfig({ baseUrl: '/api' })
// Problem bodies carry no `status`; copy the HTTP status line onto every
// thrown error so pages can tell a missing record (404) from a refused
// (403) or failed (5xx) read, and the retry policy above can tell them apart.
if (!client.interceptors.error.exists(attachHttpStatus)) {
  client.interceptors.error.use(attachHttpStatus)
}
// Lets the server end a session nobody uses although its page stays open.
const sessionActivity = createSessionActivity({
  keepAlive: () => void getCurrentUser(),
})
client.interceptors.request.use(sessionActivity.mark)

export interface TempsConsoleProps {
  extensions?: ConsoleExtensions
  baseUrl?: string
}

export const TempsConsole = ({
  extensions,
  baseUrl = '/api',
}: TempsConsoleProps) => {
  client.setConfig({ baseUrl })

  useEffect(() => watchInput(sessionActivity), [])

  // Our own HTML shell declares `lang="en"`; an edition that mounts the
  // console in its own shell may not. The console's text is English, so
  // declare it unless the host page already chose a language (WCAG 3.1.1).
  useEffect(() => {
    if (!document.documentElement.lang) document.documentElement.lang = 'en'
  }, [])

  // An API failure nobody awaited with a `catch` would otherwise end as an
  // "uncaught exception: Object" with nothing on screen.
  useEffect(
    () =>
      installUnhandledRejectionReporter((notice) =>
        toast.error(notice.title, { description: notice.description })
      ),
    []
  )

  return (
    <ThemeProvider defaultTheme="system" enableSystem attribute="class">
      <ThemeWrapper>
        <QueryClientProvider client={queryClient}>
          <ConsoleExtensionsProvider extensions={extensions}>
            <AppContent />
          </ConsoleExtensionsProvider>
        </QueryClientProvider>
        <Toaster position="top-center" />
      </ThemeWrapper>
    </ThemeProvider>
  )
}

export default TempsConsole
