// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { overview } from './overview.js'
import { BREAKDOWN_FILTERS, ENVIRONMENT_FILTER, FUNNEL_FILTERS, SCOPE_FILTERS } from './scope.js'
import { breakdown } from './breakdown.js'
import { funnelsOverview } from './funnels.js'
import { aiAgents } from './ai-agents.js'
import { aiPages } from './ai-pages.js'
import { aiPage } from './ai-page.js'
import {
  apiOverview,
  apiRoutes,
  apiCallers,
  apiIp,
  apiPath,
  apiQuery,
  apiSummary,
} from './api-traffic.js'
import { performanceInsights } from './performance.js'
import { enrichVisitorAction } from './enrich.js'
import { registerAnalyticsKeysCommands } from './keys.js'
import { registerAnalyticsConversionsCommands } from './conversions.js'
import { registerAnalyticsIdentityCommands } from './identity.js'
import { registerAnalyticsPersonsCommands } from './persons.js'
import { registerAnalyticsImpactCommands } from './impact.js'
import { registerAnalyticsDropOffCommands } from './drop-off.js'
import { registerAnalyticsErrorImpactCommands } from './error-impact.js'
import { registerAnalyticsAiCostCommands } from './ai-cost.js'
import { registerAnalyticsIncidentImpactCommands } from './incident-impact.js'
import { registerAnalyticsWhatChangedCommands } from './what-changed.js'
import { registerAnalyticsCompareCommands } from './compare.js'
import { registerAnalyticsRetentionCommands } from './retention.js'
import { registerAnalyticsSavedCommands } from './saved.js'
import { registerAnalyticsExportCommands } from './export.js'
import { registerAnalyticsExperimentsCommands } from './experiments.js'
import { identifyVisitorAction } from './identify.js'
import { fileDownloads, notFound, outboundLinks } from './auto-events.js'

function collect(value: string, previous: string[]): string[] {
  return [...previous, value]
}

export function registerAnalyticsCommands(program: Command): void {
  const analytics = program
    .command('analytics')
    .alias('stats')
    .description('View project analytics')

  registerAnalyticsKeysCommands(analytics)
  registerAnalyticsConversionsCommands(analytics)
  registerAnalyticsIdentityCommands(analytics)
  registerAnalyticsPersonsCommands(analytics)
  registerAnalyticsImpactCommands(analytics)
  registerAnalyticsDropOffCommands(analytics)
  registerAnalyticsErrorImpactCommands(analytics)
  registerAnalyticsExperimentsCommands(analytics)
  registerAnalyticsAiCostCommands(analytics)
  registerAnalyticsIncidentImpactCommands(analytics)
  registerAnalyticsWhatChangedCommands(analytics)
  registerAnalyticsCompareCommands(analytics)
  registerAnalyticsRetentionCommands(analytics)
  registerAnalyticsSavedCommands(analytics)
  registerAnalyticsExportCommands(analytics)

  SCOPE_FILTERS.addTo(
    analytics
      .command('overview')
      .alias('o')
      .description('Show analytics dashboard overview')
      .option('-p, --project <project>', 'Project slug or ID')
      .option(
        '--period <period>',
        'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
        '24h',
      )
      .option('--json', 'Output in JSON format')
  ).action(overview)

  BREAKDOWN_FILTERS.addTo(
    analytics
      .command('top <dimension>')
      .description(
        'Show breakdown by dimension: pages, referrers, browsers, os, devices, countries, regions, cities, channels, events, languages, utm_source, utm_medium, utm_campaign',
      )
      .option('-p, --project <project>', 'Project slug or ID')
      .option(
        '--period <period>',
        'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
        '24h',
      )
      .option('--limit <n>', 'Number of results (default: 20, max: 100)')
      .option('--json', 'Output in JSON format')
  ).action(breakdown)

  ENVIRONMENT_FILTER.addTo(
    analytics
      .command('outbound')
      .description('Show the outbound links visitors clicked (outbound_click events)')
      .option('-p, --project <project>', 'Project slug or ID')
      .option(
        '--period <period>',
        'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
        '7d',
      )
      .option('--limit <n>', 'Number of results (default: 20, max: 100)')
      .option('--json', 'Output in JSON format')
  ).action(outboundLinks)

  ENVIRONMENT_FILTER.addTo(
    analytics
      .command('downloads')
      .description('Show the files visitors downloaded (file_download events)')
      .option('-p, --project <project>', 'Project slug or ID')
      .option(
        '--period <period>',
        'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
        '7d',
      )
      .option('--limit <n>', 'Number of results (default: 20, max: 100)')
      .option('--json', 'Output in JSON format')
  ).action(fileDownloads)

  ENVIRONMENT_FILTER.addTo(
    analytics
      .command('not-found')
      .description('Show pages visitors could not find: 404s Temps answered and not_found events')
      .option('-p, --project <project>', 'Project slug or ID')
      .option(
        '--period <period>',
        'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
        '7d',
      )
      .option('--limit <n>', 'Number of results (default: 20, max: 100)')
      .option('--json', 'Output in JSON format')
  ).action(notFound)

  FUNNEL_FILTERS.addTo(
    analytics
      .command('funnels')
      .description('Show funnel conversion metrics for all funnels')
      .option('-p, --project <project>', 'Project slug or ID')
      .option(
        '--period <period>',
        'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
        '7d',
      )
      .option('--json', 'Output in JSON format')
  ).action(funnelsOverview)

  analytics
    .command('performance')
    .alias('speed')
    .description('Show real-user Web Vitals and optional dimension breakdowns')
    .option('-p, --project <project>', 'Project slug or ID')
    .option(
      '--period <period>',
      'Time period: today, <n>h, <n>d, <n>m (ignored with --start-date/--end-date)',
      '7d',
    )
    .option(
      '--start-date <date>',
      'Explicit window start (RFC 3339; requires --end-date)',
    )
    .option(
      '--end-date <date>',
      'Explicit window end (RFC 3339; requires --start-date)',
    )
    .option('--environment-id <id>', 'Restrict samples to one environment ID')
    .option('--deployment-id <id>', 'Restrict samples to one deployment ID')
    .option('--device <device>', 'Device filter: desktop or mobile')
    .option('--include-bots', 'Include crawler and datacenter bot samples')
    .option(
      '--group-by <dimension>',
      'Break down by path, country, region, city, device_type, browser, or operating_system',
    )
    .option('--path <path>', 'Restrict samples to one page pathname')
    .option('--country <country>', 'Restrict samples to one country')
    .option('--region <region>', 'Restrict samples to one region')
    .option('--city <city>', 'Restrict samples to one city')
    .option('--browser <browser>', 'Restrict samples to one browser')
    .option(
      '--os <operating-system>',
      'Restrict samples to one operating system',
    )
    .option('--json', 'Output in JSON format')
    .action(performanceInsights)

  ENVIRONMENT_FILTER.addTo(
    analytics
      .command('ai-agents')
      .description(
        'Show AI crawler / provider breakdown (web /analytics/ai-agents)',
      )
      .option('-p, --project <project>', 'Project slug or ID')
      .option(
        '--period <period>',
        'Time period: today, <n>h, <n>d, <n>m (e.g. 24h, 7d, 30d)',
        '24h',
      )
      .option('--limit <n>', 'Number of rows to fetch (default: 20, max: 100)')
      .option(
        '--group-by <mode>',
        'Group rows by "agent" (default) or "provider"',
        'agent',
      )
      .option('--path <path>', 'Restrict to one URL path (e.g. /docs)')
      .option('--json', 'Output in JSON format')
  ).action(aiAgents)

  ENVIRONMENT_FILTER.addTo(
    analytics
      .command('ai-pages')
      .description('Show pages crawled by AI agents, with distinct-agent counts')
      .option('-p, --project <project>', 'Project slug or ID')
      .option(
        '--period <period>',
        'Time period: today, <n>h, <n>d, <n>m (e.g. 24h, 7d, 30d)',
        '24h',
      )
      .option('--limit <n>', 'Number of pages to fetch (default: 20, max: 100)')
      .option('--path <path>', 'Restrict to one URL path (returns just that row)')
      .option(
        '--with-agents',
        'Also fetch and render the per-agent split for each page (slower)',
      )
      .option('--json', 'Output in JSON format')
  ).action(aiPages)

  ENVIRONMENT_FILTER.addTo(
    analytics
      .command('ai-page <path>')
      .description(
        'Show which agents/providers crawled a single page (e.g. /docs)',
      )
      .option('-p, --project <project>', 'Project slug or ID')
      .option(
        '--period <period>',
        'Time period: today, <n>h, <n>d, <n>m (e.g. 24h, 7d, 30d)',
        '24h',
      )
      .option('--limit <n>', 'Number of rows to fetch (default: 50, max: 100)')
      .option(
        '--group-by <mode>',
        'Group rows by "agent" (default) or "provider"',
        'agent',
      )
      .option('--json', 'Output in JSON format')
  ).action(aiPage)

  analytics
    .command('api-overview')
    .description(
      'Show API traffic timeseries (requests, errors, latency) from /api-analytics/timeseries',
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--environment-id <id>', 'Restrict traffic to one environment ID')
    .option(
      '--period <period>',
      'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
      '24h',
    )
    .option('--json', 'Output in JSON format')
    .action(apiOverview)

  analytics
    .command('api-routes')
    .description(
      'Show top API routes by request count from /api-analytics/routes',
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--environment-id <id>', 'Restrict traffic to one environment ID')
    .option(
      '--period <period>',
      'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
      '24h',
    )
    .option('--limit <n>', 'Number of routes to return (default: 20, max: 100)')
    .option('--offset <n>', 'Number of ranked routes to skip (default: 0)')
    .option(
      '--sort-by <metric>',
      'Sort by requests, latency_avg, or error_rate',
      'requests',
    )
    .option('--order <direction>', 'Sort direction: asc or desc', 'desc')
    .option('--include-synthetic', 'Include Temps status-monitor checks')
    .option('--json', 'Output in JSON format')
    .action(apiRoutes)

  analytics
    .command('api-callers')
    .description(
      'Show top API callers by client IP from /api-analytics/callers',
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--environment-id <id>', 'Restrict traffic to one environment ID')
    .option(
      '--period <period>',
      'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
      '24h',
    )
    .option(
      '--limit <n>',
      'Number of callers to return (default: 20, max: 100)',
    )
    .option('--offset <n>', 'Number of ranked callers to skip (default: 0)')
    .option('--sort-by <metric>', 'Sort by requests or error_rate', 'requests')
    .option('--order <direction>', 'Sort direction: asc or desc', 'desc')
    .option('--include-synthetic', 'Include Temps status-monitor checks')
    .option('--json', 'Output in JSON format')
    .action(apiCallers)

  analytics
    .command('api-ip <ip>')
    .description(
      'Show routes called by one client IP with latency and error analytics',
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--environment-id <id>', 'Restrict traffic to one environment ID')
    .option('--period <period>', 'Time period (e.g. 1h, 24h, 7d, 30d)', '24h')
    .option('--limit <n>', 'Rows per page (default: 20, max: 100)')
    .option('--page <n>', 'Page number', '1')
    .option(
      '--sort-by <metric>',
      'Sort by requests, latency_avg, or error_rate',
      'requests',
    )
    .option('--order <direction>', 'Sort direction: asc or desc', 'desc')
    .option('--include-synthetic', 'Include Temps status-monitor checks')
    .option('--json', 'Output in JSON format')
    .action(apiIp)

  analytics
    .command('api-path <path>')
    .description(
      'Show client IPs calling one path with latency and error analytics',
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--environment-id <id>', 'Restrict traffic to one environment ID')
    .option('--period <period>', 'Time period (e.g. 1h, 24h, 7d, 30d)', '24h')
    .option('--limit <n>', 'Rows per page (default: 20, max: 100)')
    .option('--page <n>', 'Page number', '1')
    .option('--sort-by <metric>', 'Sort by requests or error_rate', 'requests')
    .option('--order <direction>', 'Sort direction: asc or desc', 'desc')
    .option('--include-synthetic', 'Include Temps status-monitor checks')
    .option('--json', 'Output in JSON format')
    .action(apiPath)

  analytics
    .command('api-query')
    .description('Run a typed multi-dimensional API traffic aggregation')
    .option(
      '--group-by <dimensions>',
      'Comma-separated dimensions (omit for one overall rollup)',
    )
    .requiredOption(
      '--metrics <metrics>',
      'Comma-separated metrics (e.g. requests,error_rate,latency_p95)',
    )
    .option(
      '--filter <dimension:operator:value>',
      'Repeatable filter (operators: eq, not_eq, contains, starts_with, in)',
      collect,
      [],
    )
    .option('--sort-by <field>', 'Requested dimension or metric to sort by')
    .option('--order <direction>', 'Sort direction: asc or desc', 'desc')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--environment-id <id>', 'Restrict traffic to one environment ID')
    .option('--period <period>', 'Time period (e.g. 1h, 24h, 7d, 30d)', '24h')
    .option('--page <n>', 'Page number', '1')
    .option('--limit <n>', 'Rows per page (default: 20, max: 100)')
    .option('--include-synthetic', 'Include Temps status-monitor checks')
    .option('--json', 'Output in JSON format')
    .action(apiQuery)

  analytics
    .command('api-summary')
    .description(
      'Show an AI-generated summary of API traffic from /api-analytics/summary (requires AI Assistance to be configured and enabled on the project)',
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--environment-id <id>', 'Restrict traffic to one environment ID')
    .option(
      '--period <period>',
      'Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m)',
      '24h',
    )
    .option('--refresh', 'Generate a fresh summary instead of the cached one')
    .option('--json', 'Output in JSON format')
    .action(apiSummary)

  analytics
    .command('enrich <visitor-id>')
    .description(
      'Attach identity or attributes to a visitor (merges into custom_data; a null value removes a key)',
    )
    .option(
      '-d, --data <json>',
      'JSON object to merge, e.g. \'{"user_id":"user_123"}\'',
    )
    .option('-f, --file <path>', 'Read the JSON object to merge from a file')
    .option(
      '--set <key=value>',
      'Set one key to a string value (repeatable; use --data for numbers, booleans, or nested values)',
      collect,
      [],
    )
    .option(
      '--unset <key>',
      'Remove one top-level key (repeatable; sends null)',
      collect,
      [],
    )
    .option('--json', 'Output in JSON format')
    .addHelpText(
      'after',
      `
The visitor ID is a numeric ID, a visitor GUID, or the sealed enc_... ID from
the _temps_visitor_id cookie. Deployed apps using their injected
TEMPS_API_TOKEN (permission visitors:enrich) may use ONLY the sealed enc_... ID,
only for their own project, and are capped at 32 top-level keys / 8 KB.

Sources are merged lowest to highest: --file, then --data, then --set, then
--unset. Repeating a flag lets the later value win. Only the keys you send are
touched; everything already stored on the visitor is left alone.

Examples:
  $ temps analytics enrich enc_AbC123 --data '{"user_id":"user_123","email":"ada@example.com"}'
  $ temps analytics enrich 4821 --set plan=pro --set segment=enterprise
  $ temps analytics enrich 550e8400-e29b-41d4-a716-446655440000 --file ./visitor.json
  $ temps analytics enrich enc_AbC123 --unset trial_ends_at --json`,
    )
    .action(enrichVisitorAction)

  analytics
    .command('identify <visitor-id>')
    .description(
      "Label a visitor with your app's user id, as your backend would (browser identify cannot replace it)",
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .requiredOption('--user-id <id>', "Your app's id for this person (at most 256 characters)")
    .option('-d, --data <json>', 'Traits as a JSON object, e.g. \'{"plan":"pro"}\'')
    .option('--set <key=value>', 'Set one trait to a string value (repeatable)', collect, [])
    .option('--unset <key>', 'Remove one trait (repeatable; sends null)', collect, [])
    .option('--json', 'Output in JSON format')
    .addHelpText(
      'after',
      `
The visitor ID is the visitor GUID or the sealed enc_... ID from the
_temps_visitor_id cookie. Traits merge into the visitor's attributes like
\`temps analytics enrich\`, and both they and the user id are marked as set by
the server. In a cookieless project nothing is stored.

Examples:
  $ temps analytics identify enc_AbC123 -p my-site --user-id user_123
  $ temps analytics identify enc_AbC123 -p my-site --user-id user_123 --set plan=pro --json`,
    )
    .action(identifyVisitorAction)

  // Default: no subcommand shows help with available commands
  analytics.addHelpText(
    'after',
    `
Examples:
  $ temps analytics                              Show overview (last 24h)
  $ temps analytics overview -p my-app --period 7d
  $ temps analytics funnels --period 7d           Show funnel metrics
  $ temps analytics top pages -p my-app --period 30d
  $ temps analytics top referrers --period 1h
  $ temps analytics top browsers --period 48h --json
  $ temps analytics top countries --period 3m --limit 50

  Performance Insights (real-user Web Vitals):
  $ temps analytics performance -p my-app --period 7d --device desktop
  $ temps analytics speed -p my-app --period 7d --device mobile
  $ temps analytics performance -p my-app --group-by path --device mobile
  $ temps analytics performance -p my-app --start-date 2026-08-01T00:00:00Z --end-date 2026-08-08T00:00:00Z --json

  AI agents (mirrors /analytics/ai-agents):
  $ temps analytics ai-agents -p my-app --period 24h
  $ temps analytics ai-agents -p my-app --group-by provider --period 7d
  $ temps analytics ai-agents -p my-app --path /docs --json
  $ temps analytics ai-pages   -p my-app --period 24h
  $ temps analytics ai-pages   -p my-app --period 7d --with-agents --limit 10
  $ temps analytics ai-pages   -p my-app --path /pricing --json
  $ temps analytics ai-page /docs -p my-app --period 24h
  $ temps analytics ai-page /pricing -p my-app --group-by provider

  API traffic (mirrors /api-analytics/*, built on proxy_logs):
  $ temps analytics api-overview -p my-app --period 24h
  $ temps analytics api-routes   -p my-app --period 7d --limit 50
  $ temps analytics api-callers  -p my-app --period 24h --json
  $ temps analytics api-ip 203.0.113.10 -p my-app --period 7d
  $ temps analytics api-path /api/health -p my-app --sort-by error_rate
  $ temps analytics api-query -p my-app --group-by client_ip,path --metrics requests,error_rate,latency_p95 --filter method:eq:GET --json
  $ temps analytics api-summary  -p my-app --period 24h

  Visitor enrichment (merges into the visitor's custom_data):
  $ temps analytics enrich enc_AbC123 --data '{"user_id":"user_123","email":"ada@example.com"}'
  $ temps analytics enrich 4821 --set plan=pro --set segment=enterprise
  $ temps analytics enrich enc_AbC123 --unset trial_ends_at --json

  Conversions (events or pages that count as success):
  $ temps analytics conversions list -p my-site --period 30d
  $ temps analytics conversions create -p my-site --name Signup --event signup
  $ temps analytics conversions create -p my-site --name Purchase --event purchase --revenue-property amount --currency EUR
  $ temps analytics conversions breakdown -p my-site --goal-id 3 --by channel

  Visitor identity (stored ids or cookieless):
  $ temps analytics identity show -p my-site
  $ temps analytics identity set -p my-site --mode cookieless
  $ temps analytics identity set -p my-site --browser-identify refuse
  $ temps analytics identify enc_AbC123 -p my-site --user-id user_123

  Persons (every visitor identified with one user id):
  $ temps analytics persons search ada@example.com -p my-site
  $ temps analytics persons show -p my-site --user-id user_123
  $ temps analytics persons timeline -p my-site --user-id user_123 --limit 50
  $ temps analytics capabilities -p my-site

  Why a metric moved (start here):
  $ temps analytics what-changed -p my-site --metric conversion

  Impact of a change (before and after, with a verdict):
  $ temps analytics impact -p my-site --deployment 345 --metrics error_rate,p95_latency
  $ temps analytics impact -p my-site --at 2026-11-20T10:00:00Z --metrics conversion --goal-id 3
  $ temps analytics deploy-impact -p my-site --metric conversion --goal-id 3
  $ temps analytics incident-impact -p my-site --alarm 88

  Why sessions leave a funnel at a step:
  $ temps analytics drop-off 3 -p my-site --step 2

  Errors by who they reach, and whether slow pages convert less:
  $ temps analytics error-impact -p my-site --page-size 10
  $ temps analytics page-speed -p my-site --goal-id 3

  Experiments on a flag's variants, with safety checks:
  $ temps analytics experiments create -p my-site --name "New button" --flag checkout-button --control control --goal-id 3
  $ temps analytics experiments start 5 -p my-site
  $ temps analytics experiments results 5 -p my-site
  $ temps analytics experiments safety-set -p my-site --auto-stop on

  Weekly retention, split by a flag variant:
  $ temps analytics retention -p my-site --start-event signup --split flag_variant --flag-key checkout-button

  Save a question to run again, then read the path that answers it now:
  $ temps analytics saved create -p my-site --name "Errors this week" --definition '{"kind":"what_changed","metric":"error_rate","window_hours":168}'
  $ temps analytics saved list -p my-site

  Download as CSV (streamed, safe to open in a spreadsheet):
  $ temps analytics export events -p my-site --start 2026-11-01T00:00:00Z -o events.csv
  $ temps analytics export breakdown country -p my-site --level visitors -o countries.csv

  AI cost per customer and plan (gateway requests tagged user:<user id>):
  $ temps analytics ai-cost -p my-site --plan pro

  Ingest keys (for apps Temps does not deploy):
  $ temps analytics keys list   --project-id 7
  $ temps analytics keys create --project-id 7 --name "marketing site" -y
  $ temps analytics keys rotate --project-id 7 --key-id 3 --force`,
  )
}
