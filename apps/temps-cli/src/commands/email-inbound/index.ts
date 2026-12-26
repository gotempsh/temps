// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps email-inbound`: receive email through AWS SES. Setup is planned
 * before anything changes in AWS, and every address routes mail to the
 * project its owner chose; nothing here is done without being asked.
 */

import type { Command } from 'commander'
import { setTimeout as sleep } from 'node:timers/promises'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  applyInboundSetup,
  createInboundAddress,
  deleteInboundAddress,
  deleteInboundDomain,
  downloadInboundAttachment,
  getInboundCapability,
  getInboundDomain,
  getInboundHealth,
  getInboundMessage,
  getInboundStats,
  getRoundTrip,
  listInboundAddresses,
  listInboundDomains,
  listInboundMessages,
  listUnroutedMail,
  planInboundSetup,
  recheckInboundDomain,
  startRoundTrip,
  updateInboundAddress,
  updateInboundDomain,
} from '../../api/sdk.gen.js'
import type {
  InboundAddressResponse,
  InboundDomainResponse,
  InboundMessageSummaryResponse,
  InboundSetupPlanResponse,
  InboundStatsResponse,
  InboundVerdictFilter,
  RoundTripResponse,
  UnroutedMailResponse,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge } from '../../ui/table.js'
import { promptConfirm } from '../../ui/prompts.js'
import { sanitizeTerminalText } from '../../ui/terminal.js'
import {
  cancelled, failure, formatDate, header, info, json, keyValue, newline, success, warning,
} from '../../ui/output.js'
import { formatBytes } from '../server/index.js'
import { filenameFromDisposition, saveDownload } from '../errors/attachments.js'

/** How long `test` waits for the probe to arrive before reporting it pending. */
const ROUND_TRIP_WAIT_MS = 3 * 60 * 1000
const ROUND_TRIP_POLL_MS = 2000

const VERDICTS: readonly InboundVerdictFilter[] = [
  'suspicious', 'clean', 'spam', 'virus', 'dmarc_fail', 'spf_fail', 'dkim_fail',
]

/** A `--verdict` value, or an error listing the accepted ones. */
export function verdictOf(raw: string | undefined): InboundVerdictFilter | undefined {
  if (raw === undefined) return undefined
  const value = raw.trim().toLowerCase().replace(/-/g, '_')
  const match = VERDICTS.find((v) => v === value)
  if (!match) throw new Error(`--verdict must be one of ${VERDICTS.join(', ')}, got "${raw}"`)
  return match
}

/** `part` as a percentage of `whole`, for display. */
export function percentOf(part: number, whole: number): string {
  if (whole <= 0) return '0%'
  const pct = (part / whole) * 100
  return `${pct > 0 && pct < 1 ? '<1' : Math.round(pct)}%`
}

/** A positive whole-number flag, or an error naming the flag. */
export function wholeId(raw: string | undefined, flag: string): number {
  if (raw === undefined || !/^[1-9]\d*$/.test(raw) || !Number.isSafeInteger(Number(raw))) {
    throw new Error(`${flag} must be a positive whole number, got "${raw ?? ''}"`)
  }
  return Number(raw)
}

function optionalId(raw: string | undefined, flag: string): number | undefined {
  return raw === undefined ? undefined : wholeId(raw, flag)
}

/** Untrusted text (a sender, a subject) made safe for one terminal line. */
function safe(value: string | null | undefined): string {
  return value ? sanitizeTerminalText(value) : ''
}

/** `waiting` is the only state a probe leaves on its own. */
export function roundTripFinished(probe: Pick<RoundTripResponse, 'state'>): boolean {
  return probe.state !== 'waiting'
}

async function connect(): Promise<void> {
  await requireAuth()
  await setupClient()
}

async function confirmed(yes: boolean | undefined, message: string): Promise<boolean> {
  if (yes) return true
  const ok = await promptConfirm({ message, default: false })
  if (!ok) cancelled()
  return ok
}

export function registerEmailInboundCommands(program: Command): void {
  const inbound = program
    .command('email-inbound')
    .alias('inbound')
    .description('Receive email through AWS SES: domains, addresses and received mail')

  inbound
    .command('status')
    .description('Whether receiving is set up, and what is missing if not')
    .option('--json', 'Output in JSON format')
    .action(statusAction)

  inbound
    .command('plan')
    .description('Show what setting up receiving on an email domain would change in AWS, without changing it')
    .requiredOption('--email-domain-id <id>', 'Verified SES email domain ID')
    .option('--json', 'Output in JSON format')
    .action(planAction)

  inbound
    .command('setup')
    .description('Set up receiving on an email domain: shows the plan, then applies it once confirmed')
    .requiredOption('--email-domain-id <id>', 'Verified SES email domain ID')
    .option('--retention-days <days>', 'Days raw mail is kept in your S3 bucket (default 30)')
    .option('-y, --yes', 'Apply without asking')
    .action(setupAction)

  const domains = inbound.command('domains').description('Domains that receive mail')

  domains
    .command('list')
    .alias('ls')
    .description('List receiving domains')
    .option('--json', 'Output in JSON format')
    .action(listDomainsAction)

  domains
    .command('show')
    .description('Show a receiving domain, with the rule to add if its rule set is yours')
    .requiredOption('--id <id>', 'Receiving domain ID')
    .option('--json', 'Output in JSON format')
    .action(showDomainAction)

  domains
    .command('recheck')
    .description('Check the AWS side again (after adding a rule yourself) and repair what Temps owns')
    .requiredOption('--id <id>', 'Receiving domain ID')
    .action(recheckAction)

  domains
    .command('retention')
    .description('Change how many days raw mail is kept in the S3 bucket')
    .requiredOption('--id <id>', 'Receiving domain ID')
    .requiredOption('--days <days>', 'Days to keep raw mail (1-365)')
    .action(retentionAction)

  domains
    .command('remove')
    .alias('rm')
    .description('Stop receiving on a domain and delete its addresses and received mail from Temps; reports what stays in AWS')
    .requiredOption('--id <id>', 'Receiving domain ID')
    .option('-y, --yes', 'Skip confirmation')
    .action(removeDomainAction)

  domains
    .command('health')
    .description('Check MX, the receipt rule, the SNS subscription and the bucket')
    .requiredOption('--id <id>', 'Receiving domain ID')
    .option('--refresh', 'Run the checks now instead of using the last result')
    .option('--json', 'Output in JSON format')
    .action(healthAction)

  domains
    .command('test')
    .description('Send a test message to the domain through SES and wait for it to arrive')
    .requiredOption('--id <id>', 'Receiving domain ID')
    .option('--probe-id <id>', 'Show an earlier test instead of sending a new one')
    .option('--no-wait', 'Print the test ID and return without waiting')
    .option('--json', 'Output in JSON format')
    .action(testAction)

  domains
    .command('unrouted')
    .description('Mail for addresses that do not exist (kept 7 days, metadata only)')
    .requiredOption('--id <id>', 'Receiving domain ID')
    .option('--page <n>', 'Page number', '1')
    .option('--page-size <n>', 'Results per page (max 100)', '20')
    .option('--json', 'Output in JSON format')
    .action(unroutedAction)

  const addresses = inbound.command('addresses').description('Addresses that deliver mail to a project')

  addresses
    .command('list')
    .alias('ls')
    .description('List receiving addresses')
    .option('--domain-id <id>', 'Only this receiving domain')
    .option('--project-id <id>', 'Only this project')
    .option('--page <n>', 'Page number', '1')
    .option('--page-size <n>', 'Results per page (max 100)', '20')
    .option('--json', 'Output in JSON format')
    .action(listAddressesAction)

  addresses
    .command('add')
    .description('Route an address (local part @ receiving domain) to a project')
    .requiredOption('--domain-id <id>', 'Receiving domain ID')
    .requiredOption('--local-part <name>', 'The part before @, e.g. support')
    .requiredOption('--project-id <id>', 'Project that receives the mail')
    .option('--name <name>', 'A label for the address')
    .option('--deliver-suspicious', 'Also send the email.received webhook for mail that fails the spam or DMARC check (all mail is stored; mail failing the virus scan never sends it)')
    .action(addAddressAction)

  addresses
    .command('update')
    .description('Rename an address or change whether suspicious mail sends the email.received webhook')
    .requiredOption('--id <id>', 'Address ID')
    .option('--name <name>', 'A label for the address')
    .option('--deliver-suspicious', 'Send the email.received webhook for mail that fails the spam or DMARC check (never for mail failing the virus scan)')
    .option('--no-deliver-suspicious', 'Store mail that fails the spam or DMARC check without sending the webhook')
    .action(updateAddressAction)

  addresses
    .command('remove')
    .alias('rm')
    .description('Stop receiving on an address; received mail is kept')
    .requiredOption('--id <id>', 'Address ID')
    .option('-y, --yes', 'Skip confirmation')
    .action(removeAddressAction)

  const messages = inbound.command('messages').description('Received mail')

  messages
    .command('list')
    .alias('ls')
    .description('List received mail, newest first')
    .option('--project-id <id>', 'Only this project')
    .option('--domain-id <id>', 'Only this receiving domain')
    .option('--address-id <id>', 'Only this address')
    .option('--from <text>', 'Sender address contains this text')
    .option('--after <message-id>', 'Only mail stored after this message, oldest first (catch up from the last one you handled)')
    .option('--verdict <verdict>', 'Only mail with this SES verdict: suspicious, clean, spam, virus, dmarc_fail, spf_fail or dkim_fail')
    .option('--page <n>', 'Page number', '1')
    .option('--page-size <n>', 'Results per page (max 100)', '20')
    .option('--json', 'Output in JSON format')
    .action(listMessagesAction)

  inbound
    .command('stats')
    .description('How much mail arrived and how much failed spam, virus, SPF, DKIM or DMARC checks')
    .option('--project-id <id>', 'Only this project')
    .option('--domain-id <id>', 'Only this receiving domain')
    .option('--address-id <id>', 'Only this address')
    .option('--days <n>', 'Days to cover, ending today (max 90)', '30')
    .option('--json', 'Output in JSON format')
    .action(statsAction)

  messages
    .command('show')
    .description('Show a message, its verdicts, text body and attachments')
    .requiredOption('--id <id>', 'Message ID')
    .option('--json', 'Output in JSON format (includes the HTML body)')
    .action(showMessageAction)

  messages
    .command('attachment')
    .description('Save an attachment of a message to a file')
    .requiredOption('--id <id>', 'Message ID')
    .requiredOption('--attachment-id <id>', 'Attachment ID')
    .option('-o, --output <path>', 'File to write (default: the attachment name)')
    .option('-f, --force', 'Overwrite the file if it exists')
    .action(downloadAttachmentAction)
}

async function statusAction(options: { json?: boolean }): Promise<void> {
  await connect()
  const capability = await withSpinner('Checking receiving...', async () => {
    const { data, error } = await getInboundCapability({ client })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(capability)
    return
  }
  newline()
  header('Receiving email')
  keyValue('Configured', capability.configured ? 'yes' : 'no')
  keyValue('Receiving domains', capability.receiving_domains)
  keyValue('Active domains', capability.active_domains)
  if (capability.reason) warning(capability.reason)
  if (!capability.configured) {
    info('See what setup would change: temps email-inbound plan --email-domain-id <id>')
  }
  newline()
}

async function fetchPlan(emailDomainId: number): Promise<InboundSetupPlanResponse> {
  return withSpinner('Planning setup...', async () => {
    const { data, error } = await planInboundSetup({ client, body: { email_domain_id: emailDomainId } })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
}

function printPlan(plan: InboundSetupPlanResponse): void {
  newline()
  header(`Receiving on ${plan.domain}`)
  keyValue('Region', plan.region)
  keyValue('Rule set', plan.rule_set.name ?? 'temps-inbound (created)')
  keyValue('Rule', plan.rule_name)
  keyValue('Bucket', plan.bucket ?? null)
  keyValue('SNS topic', plan.topic_name)
  keyValue('Webhook', plan.webhook_url)
  if (plan.changes.length > 0) {
    header('Changes in AWS')
    for (const change of plan.changes) {
      console.log(`  ${change.action} ${change.resource} ${sanitizeTerminalText(change.name)}`)
    }
  }
  if (plan.rule_set.kind === 'user_owned') {
    warning(
      `Your active rule set ${plan.rule_set.name ?? ''} is left untouched: setup prints the rule to add to it yourself.`,
    )
  }
  header('MX record to publish')
  console.log(`  ${plan.mx_record.name} ${plan.mx_record.record_type} ${plan.mx_record.priority} ${plan.mx_record.value}`)
  if (plan.current_mx.length > 0) {
    keyValue('Current MX', plan.current_mx.join(', '))
  }
  for (const note of plan.warnings) warning(note)
  for (const blocker of plan.blockers) failure(blocker)
  newline()
}

async function planAction(options: { emailDomainId: string; json?: boolean }): Promise<void> {
  const emailDomainId = wholeId(options.emailDomainId, '--email-domain-id')
  await connect()
  const plan = await fetchPlan(emailDomainId)
  if (options.json) {
    json(plan)
    return
  }
  printPlan(plan)
  info('The IAM permissions this needs: temps email-inbound plan --email-domain-id ' + emailDomainId + ' --json')
}

async function setupAction(options: { emailDomainId: string; retentionDays?: string; yes?: boolean }): Promise<void> {
  const emailDomainId = wholeId(options.emailDomainId, '--email-domain-id')
  const retentionDays = optionalId(options.retentionDays, '--retention-days')
  await connect()
  const plan = await fetchPlan(emailDomainId)
  printPlan(plan)
  if (plan.blockers.length > 0) {
    failure('Setup cannot start until the problems above are fixed')
    return
  }
  if (!(await confirmed(options.yes, `Make these changes in AWS for ${plan.domain}?`))) return
  const domain = await withSpinner('Setting up receiving...', async () => {
    const { data, error } = await applyInboundSetup({
      client,
      body: { email_domain_id: emailDomainId, retention_days: retentionDays ?? null },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  printDomain(domain)
}

function printDomain(domain: InboundDomainResponse): void {
  newline()
  header(`Receiving domain ${domain.domain}`)
  keyValue('ID', domain.id)
  keyValue('Status', statusBadge(domain.status))
  keyValue('Region', domain.region)
  keyValue('Bucket', domain.bucket ?? null)
  keyValue('Retention', `${domain.retention_days} days`)
  keyValue('Rule set', domain.rule_set_name ?? null)
  keyValue('SNS subscription', domain.subscription_confirmed_at ? 'confirmed' : 'waiting for AWS')
  keyValue('Last received', domain.last_received_at ? formatDate(domain.last_received_at) : null)
  keyValue(
    'MX record',
    `${domain.mx_record.name} ${domain.mx_record.record_type} ${domain.mx_record.priority} ${domain.mx_record.value}`,
  )
  if (domain.rule_problem) warning(sanitizeTerminalText(domain.rule_problem))
  if (domain.last_error) failure(sanitizeTerminalText(domain.last_error))
  if (domain.manual_rule) {
    header('Add this rule to your rule set')
    console.log(`  ${domain.manual_rule.cli_command}`)
    info(`Then run: temps email-inbound domains recheck --id ${domain.id}`)
  }
  newline()
}

async function listDomainsAction(options: { json?: boolean }): Promise<void> {
  await connect()
  const domains = await withSpinner('Fetching receiving domains...', async () => {
    const { data, error } = await listInboundDomains({ client })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data.data
  })
  if (options.json) {
    json(domains)
    return
  }
  newline()
  header(`Receiving domains (${domains.length})`)
  if (domains.length === 0) {
    info('No domain receives mail yet. Start with: temps email-inbound plan --email-domain-id <id>')
    newline()
    return
  }
  printTable<InboundDomainResponse>(domains, [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Domain', key: 'domain' },
    { header: 'Status', accessor: (d) => statusBadge(d.status) },
    { header: 'Region', key: 'region' },
    { header: 'Retention', accessor: (d) => `${d.retention_days}d` },
    { header: 'Last received', accessor: (d) => (d.last_received_at ? formatDate(d.last_received_at) : '') },
  ], { style: 'minimal' })
  newline()
}

async function showDomainAction(options: { id: string; json?: boolean }): Promise<void> {
  const id = wholeId(options.id, '--id')
  await connect()
  const domain = await withSpinner('Fetching receiving domain...', async () => {
    const { data, error } = await getInboundDomain({ client, path: { id } })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(domain)
    return
  }
  printDomain(domain)
}

async function recheckAction(options: { id: string }): Promise<void> {
  const id = wholeId(options.id, '--id')
  await connect()
  const domain = await withSpinner('Checking AWS again...', async () => {
    const { data, error } = await recheckInboundDomain({ client, path: { id } })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  printDomain(domain)
}

async function retentionAction(options: { id: string; days: string }): Promise<void> {
  const id = wholeId(options.id, '--id')
  const days = wholeId(options.days, '--days')
  await connect()
  await withSpinner('Updating retention...', async () => {
    const { error } = await updateInboundDomain({ client, path: { id }, body: { retention_days: days } })
    if (error) throw new Error(getErrorMessage(error))
  })
  success(`Raw mail on receiving domain ${id} is now kept ${days} days`)
}

async function removeDomainAction(options: { id: string; yes?: boolean }): Promise<void> {
  const id = wholeId(options.id, '--id')
  await connect()
  const message = `Stop receiving on domain ${id}? Its addresses and the mail they received are deleted from Temps. The raw messages stay in your S3 bucket until they expire.`
  if (!(await confirmed(options.yes, message))) return
  const result = await withSpinner('Removing the receiving setup...', async () => {
    const { data, error } = await deleteInboundDomain({ client, path: { id } })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  success(`Receiving domain ${id} removed`)
  if (result.left_in_aws.length > 0) {
    warning('Left in AWS (remove them yourself if you no longer need them):')
    for (const item of result.left_in_aws) console.log(`  ${sanitizeTerminalText(item)}`)
  }
}

async function healthAction(options: { id: string; refresh?: boolean; json?: boolean }): Promise<void> {
  const id = wholeId(options.id, '--id')
  await connect()
  const health = await withSpinner('Checking receiving health...', async () => {
    const { data, error } = await getInboundHealth({
      client,
      path: { id },
      query: { refresh: options.refresh ?? false },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(health)
    return
  }
  newline()
  header(`Health of ${health.domain}: ${statusBadge(health.overall)}`)
  for (const section of health.sections) {
    header(section.title)
    for (const check of section.checks) {
      console.log(`  ${statusBadge(check.status)} ${check.title}: ${sanitizeTerminalText(check.reason)}`)
      if (check.fix) console.log(`    Fix: ${sanitizeTerminalText(check.fix)}`)
    }
  }
  keyValue('Checked', formatDate(health.checked_at))
  newline()
}

function printProbe(probe: RoundTripResponse): void {
  keyValue('Test', probe.id)
  keyValue('State', statusBadge(probe.state))
  keyValue('Recipient', probe.recipient)
  if (probe.latency_ms !== null && probe.latency_ms !== undefined) {
    keyValue('Arrived after', `${(probe.latency_ms / 1000).toFixed(1)} s`)
  }
  keyValue('Detail', probe.detail)
}

async function fetchProbe(id: number, probeId: string): Promise<RoundTripResponse> {
  const { data, error } = await getRoundTrip({ client, path: { id, probe_id: probeId } })
  if (error || !data) throw new Error(getErrorMessage(error))
  return data
}

async function testAction(options: { id: string; probeId?: string; wait: boolean; json?: boolean }): Promise<void> {
  const id = wholeId(options.id, '--id')
  await connect()
  let probe = options.probeId
    ? await withSpinner('Fetching the test...', () => fetchProbe(id, options.probeId as string))
    : await withSpinner('Sending a test message...', async () => {
      const { data, error } = await startRoundTrip({ client, path: { id } })
      if (error || !data) throw new Error(getErrorMessage(error))
      return data
    })
  if (options.wait && !options.probeId) {
    const deadline = Date.now() + ROUND_TRIP_WAIT_MS
    probe = await withSpinner('Waiting for the message to arrive...', async () => {
      let current = probe
      while (!roundTripFinished(current) && Date.now() < deadline) {
        await sleep(ROUND_TRIP_POLL_MS)
        current = await fetchProbe(id, current.id)
      }
      return current
    })
  }
  if (options.json) {
    json(probe)
    return
  }
  newline()
  printProbe(probe)
  if (probe.state === 'received') success('Mail sent through SES reached Temps')
  else if (!roundTripFinished(probe)) {
    info(`Check again: temps email-inbound domains test --id ${id} --probe-id ${probe.id}`)
  } else failure(`The test did not arrive: run temps email-inbound domains health --id ${id} --refresh`)
}

function pageOf(raw: string, flag: string): number {
  return wholeId(raw, flag)
}

async function unroutedAction(options: { id: string; page: string; pageSize: string; json?: boolean }): Promise<void> {
  const id = wholeId(options.id, '--id')
  const page = pageOf(options.page, '--page')
  const page_size = pageOf(options.pageSize, '--page-size')
  await connect()
  const result = await withSpinner('Fetching unrouted mail...', async () => {
    const { data, error } = await listUnroutedMail({ client, path: { id }, query: { page, page_size } })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(result)
    return
  }
  newline()
  header(`Unrouted mail (${result.total})`)
  if (result.data.length === 0) {
    info('No mail arrived for an address that does not exist in the last 7 days')
    newline()
    return
  }
  printTable<UnroutedMailResponse>(result.data, [
    { header: 'Received', accessor: (m) => formatDate(m.received_at) },
    { header: 'To', key: 'recipient' },
    { header: 'From', key: 'from_address' },
    { header: 'Subject', accessor: (m) => m.subject ?? '' },
  ], { style: 'minimal' })
  info(`Page ${result.page} of ${Math.max(result.total_pages, 1)}`)
  info('Route one with: temps email-inbound addresses add --domain-id <id> --local-part <name> --project-id <id>')
}

async function listAddressesAction(options: {
  domainId?: string
  projectId?: string
  page: string
  pageSize: string
  json?: boolean
}): Promise<void> {
  const inbound_domain_id = optionalId(options.domainId, '--domain-id')
  const project_id = optionalId(options.projectId, '--project-id')
  const page = pageOf(options.page, '--page')
  const page_size = pageOf(options.pageSize, '--page-size')
  await connect()
  const result = await withSpinner('Fetching addresses...', async () => {
    const { data, error } = await listInboundAddresses({
      client,
      query: { inbound_domain_id, project_id, page, page_size },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(result)
    return
  }
  newline()
  header(`Receiving addresses (${result.total})`)
  if (result.data.length === 0) {
    info('No address receives mail yet: temps email-inbound addresses add --help')
    newline()
    return
  }
  printTable<InboundAddressResponse>(result.data, [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Address', accessor: (a) => a.address ?? a.local_part },
    { header: 'Project', key: 'project_id' },
    { header: 'Name', accessor: (a) => a.name ?? '' },
    { header: 'Suspicious mail', accessor: (a) => (a.deliver_suspicious ? 'announced' : 'stored only') },
  ], { style: 'minimal' })
  info(`Page ${result.page} of ${Math.max(result.total_pages, 1)}`)
}

async function addAddressAction(options: {
  domainId: string
  localPart: string
  projectId: string
  name?: string
  deliverSuspicious?: boolean
}): Promise<void> {
  const id = wholeId(options.domainId, '--domain-id')
  const project_id = wholeId(options.projectId, '--project-id')
  await connect()
  const address = await withSpinner('Adding the address...', async () => {
    const { data, error } = await createInboundAddress({
      client,
      path: { id },
      body: {
        local_part: options.localPart,
        project_id,
        name: options.name ?? null,
        deliver_suspicious: options.deliverSuspicious ?? false,
      },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  success(`${safe(address.address ?? address.local_part)} now delivers to project ${address.project_id} (address ${address.id})`)
}

async function updateAddressAction(options: { id: string; name?: string; deliverSuspicious?: boolean }): Promise<void> {
  const id = wholeId(options.id, '--id')
  if (options.name === undefined && options.deliverSuspicious === undefined) {
    failure('Nothing to change: pass --name, --deliver-suspicious or --no-deliver-suspicious')
    return
  }
  await connect()
  await withSpinner('Updating the address...', async () => {
    const { error } = await updateInboundAddress({
      client,
      path: { id },
      body: { name: options.name ?? null, deliver_suspicious: options.deliverSuspicious ?? null },
    })
    if (error) throw new Error(getErrorMessage(error))
  })
  success(`Address ${id} updated`)
}

async function removeAddressAction(options: { id: string; yes?: boolean }): Promise<void> {
  const id = wholeId(options.id, '--id')
  await connect()
  if (!(await confirmed(options.yes, `Stop receiving on address ${id}? Mail it received is kept.`))) return
  await withSpinner('Removing the address...', async () => {
    const { error } = await deleteInboundAddress({ client, path: { id } })
    if (error) throw new Error(getErrorMessage(error))
  })
  success(`Address ${id} removed`)
}

async function listMessagesAction(options: {
  projectId?: string
  domainId?: string
  addressId?: string
  from?: string
  after?: string
  verdict?: string
  page: string
  pageSize: string
  json?: boolean
}): Promise<void> {
  const query = {
    after: options.after,
    verdict: verdictOf(options.verdict),
    project_id: optionalId(options.projectId, '--project-id'),
    inbound_domain_id: optionalId(options.domainId, '--domain-id'),
    address_id: optionalId(options.addressId, '--address-id'),
    from: options.from,
    page: pageOf(options.page, '--page'),
    page_size: pageOf(options.pageSize, '--page-size'),
  }
  await connect()
  const result = await withSpinner('Fetching received mail...', async () => {
    const { data, error } = await listInboundMessages({ client, query })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(result)
    return
  }
  newline()
  header(`Received mail (${result.total})`)
  if (result.data.length === 0) {
    info('No mail received yet')
    newline()
    return
  }
  printTable<InboundMessageSummaryResponse>(result.data, [
    { header: 'ID', key: 'id' },
    { header: 'Received', accessor: (m) => formatDate(m.received_at) },
    { header: 'To', key: 'recipient' },
    { header: 'From', key: 'from_address' },
    { header: 'Subject', accessor: (m) => m.subject ?? '' },
  ], { style: 'minimal' })
  if (options.after) {
    const last = result.data[result.data.length - 1]
    if (last && result.total > result.data.length) info(`More since then: --after ${last.id}`)
    return
  }
  info(`Page ${result.page} of ${Math.max(result.total_pages, 1)}`)
}

async function statsAction(options: {
  projectId?: string
  domainId?: string
  addressId?: string
  days: string
  json?: boolean
}): Promise<void> {
  const query = {
    project_id: optionalId(options.projectId, '--project-id'),
    inbound_domain_id: optionalId(options.domainId, '--domain-id'),
    address_id: optionalId(options.addressId, '--address-id'),
    days: wholeId(options.days, '--days'),
  }
  await connect()
  const stats = await withSpinner('Counting received mail...', async () => {
    const { data, error } = await getInboundStats({ client, query })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(stats)
    return
  }
  printStats(stats)
}

export function printStats(stats: InboundStatsResponse): void {
  const t = stats.totals
  newline()
  header(`Received mail, last ${stats.days} days`)
  if (t.received === 0) {
    info('No mail received in this window')
    if (stats.unrouted) info(`${stats.unrouted} sent to addresses nobody created: email-inbound domains unrouted <id>`)
    newline()
    return
  }
  const share = (n: number) => `${n} (${percentOf(n, t.received)})`
  keyValue('Received', String(t.received))
  keyValue('Suspicious', share(t.suspicious))
  keyValue('Spam', share(t.spam))
  keyValue('Virus', share(t.virus))
  keyValue('DMARC failed', share(t.dmarc_fail))
  keyValue('SPF failed', share(t.spf_fail))
  keyValue('DKIM failed', share(t.dkim_fail))
  if (stats.unrouted !== null && stats.unrouted !== undefined) {
    keyValue('Unrouted (last 7 days max)', String(stats.unrouted))
  }
  if (stats.senders.length > 0) {
    newline()
    header('Top sender domains')
    printTable(stats.senders.map((s) => ({ ...s, domain: safe(s.domain) })), [
      { header: 'Domain', key: 'domain' },
      { header: 'Received', accessor: (s) => String(s.received) },
      { header: 'Suspicious', accessor: (s) => String(s.suspicious) },
      { header: 'SPF fail', accessor: (s) => String(s.spf_fail) },
      { header: 'DKIM fail', accessor: (s) => String(s.dkim_fail) },
      { header: 'DMARC fail', accessor: (s) => String(s.dmarc_fail) },
    ], { style: 'minimal' })
  }
  newline()
}

async function showMessageAction(options: { id: string; json?: boolean }): Promise<void> {
  await connect()
  const message = await withSpinner('Fetching the message...', async () => {
    const { data, error } = await getInboundMessage({ client, path: { id: options.id } })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(message)
    return
  }
  newline()
  header(safe(message.subject) || '(no subject)')
  keyValue('From', message.from_name ? `${message.from_name} <${message.from_address}>` : message.from_address)
  keyValue('To', message.to.join(', ') || message.recipient)
  if (message.cc.length > 0) keyValue('Cc', message.cc.join(', '))
  keyValue('Received', formatDate(message.received_at))
  keyValue('Size', formatBytes(message.size_bytes))
  keyValue(
    'Verdicts',
    `spam ${message.spam_verdict ?? '-'}, virus ${message.virus_verdict ?? '-'}, ` +
      `SPF ${message.spf_verdict ?? '-'}, DKIM ${message.dkim_verdict ?? '-'}, DMARC ${message.dmarc_verdict ?? '-'}`,
  )
  newline()
  if (message.text_body) {
    for (const line of message.text_body.split(/\r?\n/)) console.log(sanitizeTerminalText(line))
  } else if (message.html_body) {
    info('This message has only an HTML body: see it with --json or in the console')
  }
  if (message.body_truncated) warning('The body was cut at the size limit; the full message is in your S3 bucket')
  if (message.attachments.length > 0) {
    header(`Attachments (${message.attachments.length})`)
    for (const attachment of message.attachments) {
      console.log(
        `  ${attachment.id}  ${safe(attachment.filename) || '(unnamed)'}  ${safe(attachment.content_type)}  ${formatBytes(attachment.size_bytes)}`,
      )
    }
    info(`Save one with: temps email-inbound messages attachment --id ${message.id} --attachment-id <id>`)
  }
  newline()
}

async function downloadAttachmentAction(options: {
  id: string
  attachmentId: string
  output?: string
  force?: boolean
}): Promise<void> {
  const attachmentId = wholeId(options.attachmentId, '--attachment-id')
  await connect()
  const { bytes, name } = await withSpinner('Downloading attachment...', async () => {
    const { data, error, response } = await downloadInboundAttachment({
      client,
      path: { id: options.id, attachment_id: attachmentId },
      parseAs: 'blob',
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return {
      bytes: new Uint8Array(await data.arrayBuffer()),
      name: filenameFromDisposition(response?.headers.get('content-disposition') ?? null, `attachment-${attachmentId}`),
    }
  })
  const output = options.output ?? name
  if (!(await saveDownload(output, bytes, options.force ?? false))) {
    failure(`${output} exists; pass --force to overwrite it or --output to choose another file`)
    return
  }
  success(`Saved ${formatBytes(bytes.byteLength)} to ${output}`)
}
