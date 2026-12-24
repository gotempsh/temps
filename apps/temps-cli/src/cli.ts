// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Command } from 'commander'
import { registerPluginCommands } from './commands/plugin/index.js'
import chalk from 'chalk'
import { colors, icons } from './ui/output.js'
import { setQuietMode } from './ui/spinner.js'
import { handleError } from './utils/errors.js'
import { EXIT_FAILURE, markFailed } from './utils/exit-status.js'
import { createRequire } from 'module'
import { listContexts, contextExists } from './config/contexts.js'
import { announceCommandMaturity } from './lib/feature-maturity.js'

// Import command modules
import { registerAuthCommands } from './commands/auth/index.js'
import { registerContextCommands } from './commands/context/index.js'
import { registerConfigureCommand } from './commands/configure.js'
import { registerSetupCommand } from './commands/setup/index.js'
import { registerStartCommands } from './commands/start/index.js'
import { registerEndpointCommands } from './commands/endpoints.js'
import { registerProjectsCommands } from './commands/projects/index.js'
import { registerDeployCommands } from './commands/deploy/index.js'
import { registerDomainsCommands } from './commands/domains/index.js'
import { registerEnvironmentsCommands } from './commands/environments/index.js'
import { registerProvidersCommands } from './commands/providers/index.js'
import { registerBackupsCommands } from './commands/backups/index.js'
import { registerRuntimeLogsCommand } from './commands/runtime-logs.js'
import { registerNotificationsCommands } from './commands/notifications/index.js'
import { registerDnsCommands } from './commands/dns/index.js'
import { registerServicesCommands } from './commands/services/index.js'
import { registerSettingsCommands } from './commands/settings/index.js'
import { registerUsersCommands } from './commands/users/index.js'
import { registerApiKeysCommands } from './commands/apikeys/index.js'
import { registerTeamsCommands } from './commands/teams/index.js'
import { registerProjectGroupsCommands } from './commands/project-groups/index.js'
import { registerInstantiationsCommands } from './commands/instantiations/index.js'
import { registerMonitorsCommands } from './commands/monitors/index.js'
import { registerWebhooksCommands } from './commands/webhooks/index.js'
import { registerContainersCommands } from './commands/containers/index.js'
import { registerClusterCommands } from './commands/cluster/index.js'
import { registerNodesCommands } from './commands/nodes/index.js'
import { registerTunnelsCommands } from './commands/tunnels/index.js'
import { registerDocsCommand } from './commands/docs.js'
import { registerTokensCommands } from './commands/tokens/index.js'
import { registerErrorsCommands } from './commands/errors/index.js'
import { registerMetricsCommands } from './commands/metrics/index.js'
import { registerServerCommands } from './commands/server/index.js'
import { registerTracesCommands } from './commands/traces/index.js'
import { registerFacetsCommands } from './commands/facets/index.js'
import { registerIngressCommands } from './commands/ingress/index.js'
import { registerOtelForwardCommands } from './commands/otel-forward/index.js'
import { registerVaultRunCommand } from './commands/vault/run.js'
import { registerOtelCommands } from './commands/otel/index.js'
import { registerKvCommands } from './commands/kv/index.js'
import { registerFlagsCommands } from './commands/flags/index.js'
import { registerSurveysCommands } from './commands/surveys/index.js'
import { registerDataCommands } from './commands/data/index.js'
import { registerBlobCommands } from './commands/blob/index.js'
import { registerDsnCommands } from './commands/dsn/index.js'
import { registerScansCommands } from './commands/scans/index.js'
import { registerCustomDomainsCommands } from './commands/custom-domains/index.js'
import { registerDnsProvidersCommands } from './commands/dns-providers/index.js'
import { registerRegistryLoginsCommands } from './commands/registry-logins/index.js'
import { registerDeliveryProfilesCommands } from './commands/delivery-profiles/index.js'
import { registerDeliveryCommands } from './commands/delivery/index.js'
import { registerIpAccessCommands } from './commands/ip-access/index.js'
import { registerPreviewGatewayCommands } from './commands/preview-gateway/index.js'
import { registerEdgeRulesCommands } from './commands/edge-rules/index.js'
import { registerNetworkPolicyCommands } from './commands/network-policy/index.js'
import { registerAuditCommands } from './commands/audit/index.js'
import { registerApprovalsCommands } from './commands/approvals/index.js'
import { registerProxyLogsCommands } from './commands/proxy-logs/index.js'
import { registerGlobalLogsCommands } from './commands/global-logs/index.js'
import { registerEmailDomainsCommands } from './commands/email-domains/index.js'
import { registerEmailInboundCommands } from './commands/email-inbound/index.js'
import { registerEmailProvidersCommands } from './commands/email-providers/index.js'
import { registerIncidentsCommands } from './commands/incidents/index.js'
import { registerStatusPagesCommands } from './commands/status-pages/index.js'
import { registerAlarmsCommands } from './commands/alarms/index.js'
import { registerEmailsCommands } from './commands/emails/index.js'
import { registerLoadBalancerCommands } from './commands/load-balancer/index.js'
import { registerImportsCommands } from './commands/imports/index.js'
import { registerTemplatesCommands } from './commands/templates/index.js'
import { registerPlatformCommands } from './commands/platform/index.js'
import { registerPresetsCommands } from './commands/presets/index.js'
import { registerAnalyticsCommands } from './commands/analytics/index.js'
import { registerFunnelsCommands } from './commands/funnels/index.js'
import { registerNotificationPreferencesCommands } from './commands/notification-preferences/index.js'
import { registerSecurityNotificationsCommands } from './commands/security-notifications/index.js'
import { registerSkillsCommands } from './commands/skills/index.js'
import { registerMcpServersCommands } from './commands/mcp-servers/index.js'
import { registerMcpCommands } from './commands/mcp/index.js'
import { registerSecretsCommands } from './commands/secrets/index.js'
import { registerSandboxCommands } from './commands/sandbox/index.js'
import { registerRunCommand } from './commands/run/index.js'
import { registerDurableWorkflowCommands } from './commands/workflows/index.js'
import { registerWorkflowCommands } from './commands/workflow/index.js'
import { registerRevenueCommands } from './commands/revenue/index.js'
import { registerSessionReplayCommands } from './commands/session-replay/index.js'
import { registerTraefikDiscoveryCommands } from './commands/traefik-discovery/index.js'

// Developer workflow commands
import { registerInitCommand } from './commands/init/index.js'
import { registerLinkCommand } from './commands/link/index.js'
import { registerUpCommand } from './commands/up/index.js'
import { registerStatusCommand } from './commands/status/index.js'
import { registerAiCommands } from './commands/ai/index.js'
import { registerInstancesCommands } from './commands/instances/index.js'
import { registerEnvSyncCommands } from './commands/env-sync/index.js'
import { registerRollbackCommand } from './commands/rollback/index.js'
import { registerOpenCommand } from './commands/open/index.js'
import { registerExecCommands } from './commands/exec/index.js'
import { registerDevCommand } from './commands/dev/index.js'
import { registerCloudCommands } from './commands/cloud/index.js'

// Read version from package.json
const require = createRequire(import.meta.url)
const pkg = require('../package.json')
const VERSION = pkg.version

const LOGO = `
${chalk.cyan('╔════════════════════════════════════════╗')}
${chalk.cyan('║')}  ${chalk.bold.white('⚡ TEMPS CLI')}                          ${chalk.cyan('║')}
${chalk.cyan('║')}  ${chalk.gray('Deployment Platform for Modern Apps')}   ${chalk.cyan('║')}
${chalk.cyan('╚════════════════════════════════════════╝')}
`

export function createProgram(): Command {
  const program = new Command()

  program
    .name('temps')
    .description('CLI for Temps deployment platform')
    .version(VERSION, '-V, --version', 'Display version number')
    .option('--no-color', 'Disable colored output')
    .option('--debug', 'Enable debug output')
    .option(
      '--target-context <name>',
      'Target this context for this command only, without changing the ' +
        'active context (see `temps context list`). Prefer this over ' +
        '`temps context use` / relying on `login`\'s side effect of ' +
        'flipping which context is active — that shared, mutable state is ' +
        'easy to drift out from under you (e.g. across scripts, shells, or ' +
        'agent sessions) and a command then silently runs against the ' +
        'wrong server. Equivalent to setting TEMPS_CONTEXT for just this ' +
        'invocation. Named distinctly from `login`/`logout`\'s own ' +
        '`--context <name>` (which names a context to save/remove, not ' +
        'target) so the two never collide when both could apply to the ' +
        'same invocation.'
    )
    .hook('preAction', async (thisCommand, actionCommand) => {
      const opts = thisCommand.opts()
      if (opts.debug) {
        process.env.DEBUG = '1'
      }
      if (opts.noColor) {
        chalk.level = 0
      }
      if (opts.targetContext) {
        // Validate eagerly and exit rather than letting an unrecognized name
        // silently fall through to whatever the legacy single-instance
        // store (or on-disk `isActive` flag) happens to point at — that
        // silent fallback is exactly the failure mode this flag exists to
        // prevent. A typo in --target-context must be loud, not quietly wrong.
        const contexts = await listContexts()
        if (!contextExists(opts.targetContext, contexts)) {
          const names = contexts.map((c) => c.name).join(', ') || '(none configured)'
          process.stderr.write(
            `Error: --target-context "${opts.targetContext}" does not match any configured context.\n` +
              `Available: ${names}\n` +
              `Run \`temps context list\` to see all contexts, or \`temps login <url>\` to add this one.\n`
          )
          // Hard exit — a preAction hook returning doesn't stop the action
          // handler from still running afterward, and letting an invalid
          // --target-context silently continue (e.g. falling back to the
          // legacy single-instance store) is exactly the failure mode this
          // flag exists to prevent.
          process.exit(1)
        }
        process.env.TEMPS_CONTEXT = opts.targetContext
      }
      // Any leaf command invoked with --json should render machine-readable
      // output only: suppress spinners and other terminal chrome so callers
      // can pipe stdout to `jq` or parse it directly.
      if (actionCommand?.opts().json) {
        setQuietMode(true)
      }
      if (actionCommand) {
        await announceCommandMaturity(actionCommand, thisCommand)
      }
    })

  // Register all command modules
  registerAuthCommands(program)
  registerContextCommands(program)
  registerConfigureCommand(program)
  registerProjectsCommands(program)
  registerDeployCommands(program)
  registerDomainsCommands(program)
  registerEnvironmentsCommands(program)
  registerProvidersCommands(program)
  registerBackupsCommands(program)
  registerRuntimeLogsCommand(program)
  registerNotificationsCommands(program)
  registerDnsCommands(program)
  registerServicesCommands(program)
  registerSettingsCommands(program)
  registerUsersCommands(program)
  registerTeamsCommands(program)
  registerProjectGroupsCommands(program)
  registerInstantiationsCommands(program)
  registerApiKeysCommands(program)
  registerMonitorsCommands(program)
  registerWebhooksCommands(program)
  registerContainersCommands(program)
  registerClusterCommands(program)
  registerNodesCommands(program)
  registerTunnelsCommands(program)
  registerTokensCommands(program)
  registerErrorsCommands(program)
  registerMetricsCommands(program)
  registerServerCommands(program)
  registerTracesCommands(program)
  registerFacetsCommands(program)
  registerIngressCommands(program)
  registerOtelForwardCommands(program)
  registerVaultRunCommand(program)
  registerOtelCommands(program)
  registerKvCommands(program)
  registerFlagsCommands(program)
  registerSurveysCommands(program)
  registerDataCommands(program)
  registerBlobCommands(program)
  registerDsnCommands(program)
  registerScansCommands(program)
  registerCustomDomainsCommands(program)
  registerDnsProvidersCommands(program)
  registerRegistryLoginsCommands(program)
  registerDeliveryProfilesCommands(program)
  registerDeliveryCommands(program)
  registerIpAccessCommands(program)
  registerPreviewGatewayCommands(program)
  registerEdgeRulesCommands(program)
  registerNetworkPolicyCommands(program)
  registerAuditCommands(program)
  registerApprovalsCommands(program)
  registerProxyLogsCommands(program)
  registerGlobalLogsCommands(program)
  registerEmailDomainsCommands(program)
  registerEmailInboundCommands(program)
  registerEmailProvidersCommands(program)
  registerIncidentsCommands(program)
  registerStatusPagesCommands(program)
  registerAlarmsCommands(program)
  registerEmailsCommands(program)
  registerLoadBalancerCommands(program)
  registerImportsCommands(program)
  registerTemplatesCommands(program)
  registerPlatformCommands(program)
  registerPresetsCommands(program)
  registerAnalyticsCommands(program)
  registerFunnelsCommands(program)
  registerNotificationPreferencesCommands(program)
  registerSecurityNotificationsCommands(program)
  registerSkillsCommands(program)
  registerMcpServersCommands(program)
  registerMcpCommands(program)
  registerSecretsCommands(program)
  registerSandboxCommands(program)
  registerRunCommand(program)
  registerWorkflowCommands(program)
  registerDurableWorkflowCommands(program)
  registerRevenueCommands(program)
  registerSessionReplayCommands(program)
  registerTraefikDiscoveryCommands(program)

  // Developer workflow commands
  registerInitCommand(program)
  registerLinkCommand(program)
  registerUpCommand(program)
  registerStatusCommand(program)
  registerAiCommands(program)
  registerInstancesCommands(program)
  registerEnvSyncCommands(program)
  registerRollbackCommand(program)
  registerOpenCommand(program)
  registerExecCommands(program)
  registerDevCommand(program)
  registerCloudCommands(program)
  registerPluginCommands(program)

  registerDocsCommand(program)
  registerSetupCommand(program)
  registerStartCommands(program)

  // Last: these add commands to the groups registered above.
  registerEndpointCommands(program)

  // Custom help
  program.addHelpText('beforeAll', LOGO)

  program.addHelpText(
    'after',
    `
${colors.bold('Quick Start:')}
  ${colors.muted('$')} temps login                    ${colors.muted('# Authenticate with Temps')}
  ${colors.muted('$')} temps init                     ${colors.muted('# Initialize project in current directory')}
  ${colors.muted('$')} temps up                       ${colors.muted('# Deploy from current directory')}
  ${colors.muted('$')} temps status                   ${colors.muted('# View project status')}

${colors.bold('Common Commands:')}
  ${colors.muted('$')} temps link my-app              ${colors.muted('# Link directory to a project')}
  ${colors.muted('$')} temps open                     ${colors.muted('# Open project URL in browser')}
  ${colors.muted('$')} temps rollback                 ${colors.muted('# Rollback to previous deployment')}
  ${colors.muted('$')} temps env:pull                 ${colors.muted('# Pull env vars to .env file')}
  ${colors.muted('$')} temps env:push                 ${colors.muted('# Push .env file to project')}
  ${colors.muted('$')} temps cloud login               ${colors.muted('# Connect to Temps Cloud')}
  ${colors.muted('$')} temps instances list            ${colors.muted('# Manage server instances')}

${colors.bold('Documentation:')}
  ${colors.primary('https://temps.dev/docs')}

${colors.bold('Support:')}
  ${colors.primary('https://github.com/kfs/temps/issues')}
`
  )

  return program
}

/** Printed when the process is about to exit while the command is still running. */
export const UNFINISHED_COMMAND_MESSAGE =
  'The command stopped before it finished: it was waiting for something that can no longer arrive ' +
  '(for example an answer to a prompt, with no interactive terminal on stdin). ' +
  'Pass the flags it asks for (and --yes where supported) to run it unattended.'

/**
 * Run the CLI. The exit status is decided here for every command (see
 * `utils/exit-status.ts`): an error thrown by an action is reported and exits
 * non-zero through `handleError`, a failure the action printed and returned
 * from has already set `process.exitCode`, and an action whose promise can
 * never settle — the event loop emptied while it was still waiting, which is
 * what an unanswerable prompt does under Bun — exits 1 instead of 0.
 */
export async function run(argv: string[] = process.argv, program: Command = createProgram()): Promise<void> {
  let finished = false
  const onBeforeExit = (): void => {
    process.removeListener('beforeExit', onBeforeExit)
    if (finished) return
    console.error(`\n${icons.error} ${colors.error(UNFINISHED_COMMAND_MESSAGE)}`)
    markFailed(EXIT_FAILURE)
  }
  process.on('beforeExit', onBeforeExit)

  try {
    await program.parseAsync(argv)
  } catch (error) {
    handleError(error)
  } finally {
    finished = true
    process.removeListener('beforeExit', onBeforeExit)
  }
}
