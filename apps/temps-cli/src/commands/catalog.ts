// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Every module that registers commands, and the top-level commands it
 * registers or adds to. A run loads only the modules of the command it was
 * given (see `loadProgram` in `cli.ts`), because loading all of them costs
 * several times more than most commands themselves.
 *
 * These are the only `import()`s of our own code that a command may reach: the
 * published CLI is several files, and an upgrade replaces them while a command
 * runs, so whatever a command needs has to be loaded before it starts. Inside
 * a command, import statically. `cli-loading.test.ts` checks both this and
 * that `names` is complete.
 */

import type { Command } from 'commander'

export interface CommandModule {
  /** Names and aliases of every top-level command the module creates or adds to. */
  names: readonly string[]
  load: () => Promise<(program: Command) => void>
}

/** In registration order, which is the order `temps --help` lists them in. */
export const COMMAND_MODULES: readonly CommandModule[] = [
  {
    names: ['login', 'logout', 'whoami'],
    load: async () => (await import('./auth/index.js')).registerAuthCommands,
  },
  {
    names: ['context'],
    load: async () => (await import('./context/index.js')).registerContextCommands,
  },
  {
    names: ['configure'],
    load: async () => (await import('./configure.js')).registerConfigureCommand,
  },
  {
    names: ['projects', 'project', 'p'],
    load: async () => (await import('./projects/index.js')).registerProjectsCommands,
  },
  {
    names: ['drop', 'deploy', 'deploy:static', 'deploy-static', 'deploy:image', 'deploy-image', 'deploy:local-image', 'deploy-local-image', 'deployments', 'deploys'],
    load: async () => (await import('./deploy/index.js')).registerDeployCommands,
  },
  {
    names: ['domains', 'domain'],
    load: async () => (await import('./domains/index.js')).registerDomainsCommands,
  },
  {
    names: ['environments', 'envs', 'env'],
    load: async () => (await import('./environments/index.js')).registerEnvironmentsCommands,
  },
  {
    names: ['providers', 'provider'],
    load: async () => (await import('./providers/index.js')).registerProvidersCommands,
  },
  {
    names: ['backups', 'backup'],
    load: async () => (await import('./backups/index.js')).registerBackupsCommands,
  },
  {
    names: ['runtime-logs', 'rlogs'],
    load: async () => (await import('./runtime-logs.js')).registerRuntimeLogsCommand,
  },
  {
    names: ['notifications', 'notify'],
    load: async () => (await import('./notifications/index.js')).registerNotificationsCommands,
  },
  {
    names: ['dns'],
    load: async () => (await import('./dns/index.js')).registerDnsCommands,
  },
  {
    names: ['services', 'svc'],
    load: async () => (await import('./services/index.js')).registerServicesCommands,
  },
  {
    names: ['settings'],
    load: async () => (await import('./settings/index.js')).registerSettingsCommands,
  },
  {
    names: ['users'],
    load: async () => (await import('./users/index.js')).registerUsersCommands,
  },
  {
    names: ['teams', 'access'],
    load: async () => (await import('./teams/index.js')).registerTeamsCommands,
  },
  {
    names: ['project-groups', 'pg'],
    load: async () => (await import('./project-groups/index.js')).registerProjectGroupsCommands,
  },
  {
    names: ['instantiations', 'inst'],
    load: async () => (await import('./instantiations/index.js')).registerInstantiationsCommands,
  },
  {
    names: ['apikeys', 'keys'],
    load: async () => (await import('./apikeys/index.js')).registerApiKeysCommands,
  },
  {
    names: ['monitors', 'monitoring'],
    load: async () => (await import('./monitors/index.js')).registerMonitorsCommands,
  },
  {
    names: ['webhooks', 'hooks'],
    load: async () => (await import('./webhooks/index.js')).registerWebhooksCommands,
  },
  {
    names: ['containers', 'cts'],
    load: async () => (await import('./containers/index.js')).registerContainersCommands,
  },
  {
    names: ['cluster'],
    load: async () => (await import('./cluster/index.js')).registerClusterCommands,
  },
  {
    names: ['nodes'],
    load: async () => (await import('./nodes/index.js')).registerNodesCommands,
  },
  {
    names: ['tunnels'],
    load: async () => (await import('./tunnels/index.js')).registerTunnelsCommands,
  },
  {
    names: ['tokens', 'token'],
    load: async () => (await import('./tokens/index.js')).registerTokensCommands,
  },
  {
    names: ['errors', 'error'],
    load: async () => (await import('./errors/index.js')).registerErrorsCommands,
  },
  {
    names: ['metrics', 'metric'],
    load: async () => (await import('./metrics/index.js')).registerMetricsCommands,
  },
  {
    names: ['server'],
    load: async () => (await import('./server/index.js')).registerServerCommands,
  },
  {
    names: ['traces', 'trace'],
    load: async () => (await import('./traces/index.js')).registerTracesCommands,
  },
  {
    names: ['facets'],
    load: async () => (await import('./facets/index.js')).registerFacetsCommands,
  },
  {
    names: ['ingress'],
    load: async () => (await import('./ingress/index.js')).registerIngressCommands,
  },
  {
    names: ['otel-forward'],
    load: async () => (await import('./otel-forward/index.js')).registerOtelForwardCommands,
  },
  {
    names: ['vault'],
    load: async () => (await import('./vault/run.js')).registerVaultRunCommand,
  },
  {
    names: ['otel'],
    load: async () => (await import('./otel/index.js')).registerOtelCommands,
  },
  {
    names: ['kv'],
    load: async () => (await import('./kv/index.js')).registerKvCommands,
  },
  {
    names: ['flags', 'flag'],
    load: async () => (await import('./flags/index.js')).registerFlagsCommands,
  },
  {
    names: ['surveys', 'survey'],
    load: async () => (await import('./surveys/index.js')).registerSurveysCommands,
  },
  {
    names: ['data'],
    load: async () => (await import('./data/index.js')).registerDataCommands,
  },
  {
    names: ['blob'],
    load: async () => (await import('./blob/index.js')).registerBlobCommands,
  },
  {
    names: ['dsn'],
    load: async () => (await import('./dsn/index.js')).registerDsnCommands,
  },
  {
    names: ['scans', 'scan'],
    load: async () => (await import('./scans/index.js')).registerScansCommands,
  },
  {
    names: ['custom-domains', 'cdom'],
    load: async () => (await import('./custom-domains/index.js')).registerCustomDomainsCommands,
  },
  {
    names: ['dns-provider', 'dnsp'],
    load: async () => (await import('./dns-providers/index.js')).registerDnsProvidersCommands,
  },
  {
    names: ['registry-logins'],
    load: async () => (await import('./registry-logins/index.js')).registerRegistryLoginsCommands,
  },
  {
    names: ['delivery-profiles', 'delivery-profile'],
    load: async () => (await import('./delivery-profiles/index.js')).registerDeliveryProfilesCommands,
  },
  {
    names: ['delivery'],
    load: async () => (await import('./delivery/index.js')).registerDeliveryCommands,
  },
  {
    names: ['ip-access', 'ipa'],
    load: async () => (await import('./ip-access/index.js')).registerIpAccessCommands,
  },
  {
    names: ['preview-gateway', 'pgw'],
    load: async () => (await import('./preview-gateway/index.js')).registerPreviewGatewayCommands,
  },
  {
    names: ['edge-rules', 'edge-rule'],
    load: async () => (await import('./edge-rules/index.js')).registerEdgeRulesCommands,
  },
  {
    names: ['network-policy', 'netpol'],
    load: async () => (await import('./network-policy/index.js')).registerNetworkPolicyCommands,
  },
  {
    names: ['audit'],
    load: async () => (await import('./audit/index.js')).registerAuditCommands,
  },
  {
    names: ['approvals'],
    load: async () => (await import('./approvals/index.js')).registerApprovalsCommands,
  },
  {
    names: ['proxy-logs', 'plogs'],
    load: async () => (await import('./proxy-logs/index.js')).registerProxyLogsCommands,
  },
  {
    names: ['logs', 'glogs'],
    load: async () => (await import('./global-logs/index.js')).registerGlobalLogsCommands,
  },
  {
    names: ['email-domains', 'edom'],
    load: async () => (await import('./email-domains/index.js')).registerEmailDomainsCommands,
  },
  {
    names: ['email-inbound', 'inbound'],
    load: async () => (await import('./email-inbound/index.js')).registerEmailInboundCommands,
  },
  {
    names: ['email-providers', 'eprov'],
    load: async () => (await import('./email-providers/index.js')).registerEmailProvidersCommands,
  },
  {
    names: ['incidents', 'incident'],
    load: async () => (await import('./incidents/index.js')).registerIncidentsCommands,
  },
  {
    names: ['status-pages', 'status-page'],
    load: async () => (await import('./status-pages/index.js')).registerStatusPagesCommands,
  },
  {
    names: ['alarms', 'alarm'],
    load: async () => (await import('./alarms/index.js')).registerAlarmsCommands,
  },
  {
    names: ['emails', 'email'],
    load: async () => (await import('./emails/index.js')).registerEmailsCommands,
  },
  {
    names: ['load-balancer', 'lb'],
    load: async () => (await import('./load-balancer/index.js')).registerLoadBalancerCommands,
  },
  {
    names: ['migrate', 'imports', 'import'],
    load: async () => (await import('./imports/index.js')).registerImportsCommands,
  },
  {
    names: ['templates', 'tpl'],
    load: async () => (await import('./templates/index.js')).registerTemplatesCommands,
  },
  {
    names: ['platform', 'plat'],
    load: async () => (await import('./platform/index.js')).registerPlatformCommands,
  },
  {
    names: ['presets', 'preset'],
    load: async () => (await import('./presets/index.js')).registerPresetsCommands,
  },
  {
    names: ['analytics', 'stats'],
    load: async () => (await import('./analytics/index.js')).registerAnalyticsCommands,
  },
  {
    names: ['funnels', 'funnel'],
    load: async () => (await import('./funnels/index.js')).registerFunnelsCommands,
  },
  {
    names: ['notification-preferences', 'notif-prefs'],
    load: async () => (await import('./notification-preferences/index.js')).registerNotificationPreferencesCommands,
  },
  {
    names: ['security-notifications', 'security-alerts'],
    load: async () => (await import('./security-notifications/index.js')).registerSecurityNotificationsCommands,
  },
  {
    names: ['skills', 'skill'],
    load: async () => (await import('./skills/index.js')).registerSkillsCommands,
  },
  {
    names: ['mcp-servers'],
    load: async () => (await import('./mcp-servers/index.js')).registerMcpServersCommands,
  },
  {
    names: ['mcp'],
    load: async () => (await import('./mcp/index.js')).registerMcpCommands,
  },
  {
    names: ['secrets', 'secret'],
    load: async () => (await import('./secrets/index.js')).registerSecretsCommands,
  },
  {
    names: ['sandbox'],
    load: async () => (await import('./sandbox/index.js')).registerSandboxCommands,
  },
  {
    names: ['run'],
    load: async () => (await import('./run/index.js')).registerRunCommand,
  },
  {
    names: ['workflow', 'wf'],
    load: async () => (await import('./workflow/index.js')).registerWorkflowCommands,
  },
  {
    names: ['workflows'],
    load: async () => (await import('./workflows/index.js')).registerDurableWorkflowCommands,
  },
  {
    names: ['revenue'],
    load: async () => (await import('./revenue/index.js')).registerRevenueCommands,
  },
  {
    names: ['session-replay', 'sessions', 'replay'],
    load: async () => (await import('./session-replay/index.js')).registerSessionReplayCommands,
  },
  {
    names: ['traefik-discovery'],
    load: async () => (await import('./traefik-discovery/index.js')).registerTraefikDiscoveryCommands,
  },

  // Developer workflow commands
  {
    names: ['init'],
    load: async () => (await import('./init/index.js')).registerInitCommand,
  },
  {
    names: ['link'],
    load: async () => (await import('./link/index.js')).registerLinkCommand,
  },
  {
    names: ['up'],
    load: async () => (await import('./up/index.js')).registerUpCommand,
  },
  {
    names: ['status'],
    load: async () => (await import('./status/index.js')).registerStatusCommand,
  },
  {
    names: ['ai'],
    load: async () => (await import('./ai/index.js')).registerAiCommands,
  },
  {
    names: ['instances', 'instance'],
    load: async () => (await import('./instances/index.js')).registerInstancesCommands,
  },
  {
    names: ['env:pull', 'env:push'],
    load: async () => (await import('./env-sync/index.js')).registerEnvSyncCommands,
  },
  {
    names: ['rollback'],
    load: async () => (await import('./rollback/index.js')).registerRollbackCommand,
  },
  {
    names: ['open'],
    load: async () => (await import('./open/index.js')).registerOpenCommand,
  },
  {
    names: ['exec', 'ssh'],
    load: async () => (await import('./exec/index.js')).registerExecCommands,
  },
  {
    names: ['dev'],
    load: async () => (await import('./dev/index.js')).registerDevCommand,
  },
  {
    names: ['cloud'],
    load: async () => (await import('./cloud/index.js')).registerCloudCommands,
  },
  {
    names: ['plugin'],
    load: async () => (await import('./plugin/index.js')).registerPluginCommands,
  },
  {
    names: ['docs'],
    load: async () => (await import('./docs.js')).registerDocsCommand,
  },
  {
    names: ['setup'],
    load: async () => (await import('./setup/index.js')).registerSetupCommand,
  },
  {
    names: ['start', 'stop'],
    load: async () => (await import('./start/index.js')).registerStartCommands,
  },

  // Last: the table-declared API commands (each area's `endpoints.ts`), which add
  // to the groups registered above instead of replacing them.
  {
    names: ['agents'],
    load: async () => (await import('./agents/endpoints.js')).registerAgentsEndpoints,
  },
  {
    names: ['ai'],
    load: async () => (await import('./ai/endpoints.js')).registerAiEndpoints,
  },
  {
    names: ['alarms', 'alarm'],
    load: async () => (await import('./alarms/endpoints.js')).registerAlarmsEndpoints,
  },
  {
    names: ['analytics', 'stats'],
    load: async () => (await import('./analytics/endpoints.js')).registerAnalyticsEndpoints,
  },
  {
    names: ['apikeys', 'keys'],
    load: async () => (await import('./apikeys/endpoints.js')).registerApikeysEndpoints,
  },
  {
    names: ['backups', 'backup'],
    load: async () => (await import('./backups/endpoints.js')).registerBackupsEndpoints,
  },
  {
    names: ['backups', 'backup'],
    load: async () => (await import('./backups/database-endpoints.js')).registerDatabaseBackupEndpoints,
  },
  {
    names: ['cloud'],
    load: async () => (await import('./cloud/endpoints.js')).registerCloudEndpoints,
  },
  {
    names: ['containers', 'cts'],
    load: async () => (await import('./containers/endpoints.js')).registerContainersEndpoints,
  },
  {
    names: ['custom-domains', 'cdom'],
    load: async () => (await import('./custom-domains/endpoints.js')).registerCustomDomainsEndpoints,
  },
  {
    names: ['deployments', 'deploys'],
    load: async () => (await import('./deploy/endpoints.js')).registerDeployEndpoints,
  },
  {
    names: ['dns-provider', 'dnsp'],
    load: async () => (await import('./dns-providers/endpoints.js')).registerDnsProvidersEndpoints,
  },
  {
    names: ['domains', 'domain'],
    load: async () => (await import('./domains/endpoints.js')).registerDomainsEndpoints,
  },
  {
    names: ['drives'],
    load: async () => (await import('./drives/endpoints.js')).registerDrivesEndpoints,
  },
  {
    names: ['email-providers', 'eprov'],
    load: async () => (await import('./email-providers/endpoints.js')).registerEmailProvidersEndpoints,
  },
  {
    names: ['emails', 'email'],
    load: async () => (await import('./emails/endpoints.js')).registerEmailsEndpoints,
  },
  {
    names: ['environments', 'envs', 'env'],
    load: async () => (await import('./environments/endpoints.js')).registerEnvironmentsEndpoints,
  },
  {
    names: ['errors', 'error'],
    load: async () => (await import('./errors/endpoints.js')).registerErrorsEndpoints,
  },
  {
    names: ['flags', 'flag'],
    load: async () => (await import('./flags/endpoints.js')).registerFlagsEndpoints,
  },
  {
    names: ['funnels', 'funnel'],
    load: async () => (await import('./funnels/endpoints.js')).registerFunnelsEndpoints,
  },
  {
    names: ['logs', 'glogs'],
    load: async () => (await import('./global-logs/endpoints.js')).registerGlobalLogsEndpoints,
  },
  {
    names: ['incidents', 'incident'],
    load: async () => (await import('./incidents/endpoints.js')).registerIncidentsEndpoints,
  },
  {
    names: ['ip-access', 'ipa'],
    load: async () => (await import('./ip-access/endpoints.js')).registerIpAccessEndpoints,
  },
  {
    names: ['monitors', 'monitoring'],
    load: async () => (await import('./monitors/endpoints.js')).registerMonitorsEndpoints,
  },
  {
    names: ['network-policy', 'netpol'],
    load: async () => (await import('./network-policy/endpoints.js')).registerNetworkPolicyEndpoints,
  },
  {
    names: ['notifications', 'notify'],
    load: async () => (await import('./notifications/endpoints.js')).registerNotificationsEndpoints,
  },
  {
    names: ['otel'],
    load: async () => (await import('./otel/endpoints.js')).registerOtelEndpoints,
  },
  {
    names: ['plugin'],
    load: async () => (await import('./plugin/endpoints.js')).registerPluginEndpoints,
  },
  {
    names: ['projects', 'project', 'p'],
    load: async () => (await import('./projects/endpoints.js')).registerProjectsEndpoints,
  },
  {
    names: ['providers', 'provider'],
    load: async () => (await import('./providers/endpoints.js')).registerProvidersEndpoints,
  },
  {
    names: ['proxy-logs', 'plogs'],
    load: async () => (await import('./proxy-logs/endpoints.js')).registerProxyLogsEndpoints,
  },
  {
    names: ['revenue'],
    load: async () => (await import('./revenue/endpoints.js')).registerRevenueEndpoints,
  },
  {
    names: ['sandbox'],
    load: async () => (await import('./sandbox/endpoints.js')).registerSandboxEndpoints,
  },
  {
    names: ['services', 'svc'],
    load: async () => (await import('./services/endpoints.js')).registerServicesEndpoints,
  },
  {
    names: ['settings'],
    load: async () => (await import('./settings/endpoints.js')).registerSettingsEndpoints,
  },
  {
    names: ['shield'],
    load: async () => (await import('./shield/endpoints.js')).registerShieldEndpoints,
  },
  {
    names: ['status-pages', 'status-page'],
    load: async () => (await import('./status-pages/endpoints.js')).registerStatusPagesEndpoints,
  },
  {
    names: ['templates', 'tpl'],
    load: async () => (await import('./templates/endpoints.js')).registerTemplatesEndpoints,
  },
  {
    names: ['tokens', 'token'],
    load: async () => (await import('./tokens/endpoints.js')).registerTokensEndpoints,
  },
  {
    names: ['traces', 'trace'],
    load: async () => (await import('./traces/endpoints.js')).registerTracesEndpoints,
  },
  {
    names: ['users'],
    load: async () => (await import('./users/endpoints.js')).registerUsersEndpoints,
  },
  {
    names: ['vault'],
    load: async () => (await import('./vault/endpoints.js')).registerVaultEndpoints,
  },
  {
    names: ['workflows'],
    load: async () => (await import('./workflows/endpoints.js')).registerWorkflowsEndpoints,
  },
]

/** The modules the top-level command `name` is made of; empty when no module has it. */
export function modulesFor(name: string): CommandModule[] {
  return COMMAND_MODULES.filter((module) => module.names.includes(name))
}
