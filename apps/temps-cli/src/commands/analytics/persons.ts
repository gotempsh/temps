// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics persons ...`: find a person, read their profile and what
 * they did, in order (ADR-126 D3). A person is every visitor identified with
 * the same user id, resolved when read; nothing is rewritten.
 *
 * Deleting a person is for the person running the CLI to confirm; an AI
 * assistant calling the API needs a human to approve it there.
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import {
  deleteAnalyticsPerson,
  getAnalyticsPerson,
  getAnalyticsPersonDeletion,
  getAnalyticsPersonTimeline,
  getInsightsCapabilities,
  listAnalyticsPersonDeletions,
  searchAnalyticsPersons,
  unlinkAnalyticsVisitor,
} from '../../api/sdk.gen.js'
import type {
  FirstTouch,
  InsightsCapabilities,
  PersonDeletionResponse,
  PersonSearchField,
  PersonSummary,
  TimelineItem,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { promptConfirm } from '../../ui/prompts.js'
import { newline, header, json, colors, info, keyValue, success, warning, cancelled } from '../../ui/output.js'

export const SEARCH_FIELDS: PersonSearchField[] = [
  'any',
  'user_id',
  'email',
  'name',
  'plan',
  'customer_ref',
]

export function parseSearchField(raw: string): PersonSearchField {
  const field = raw.trim().toLowerCase() as PersonSearchField
  if (!SEARCH_FIELDS.includes(field)) {
    throw new Error(`--field must be one of ${SEARCH_FIELDS.join(', ')}; got "${raw}"`)
  }
  return field
}

/** A positive whole number from a flag, or a clear error naming the flag. */
export function parsePositive(raw: string, flag: string, max?: number): number {
  const value = Number(raw)
  if (!Number.isInteger(value) || value < 1 || (max !== undefined && value > max)) {
    const range = max === undefined ? 'a whole number of 1 or more' : `a whole number from 1 to ${max}`
    throw new Error(`${flag} must be ${range}; got "${raw}"`)
  }
  return value
}

/** Exactly one of `--user-id` and `--visitor-id`. */
export function personSelector(options: {
  userId?: string
  visitorId?: string
}): { user_id?: string; visitor_id?: number } {
  const hasUser = options.userId !== undefined && options.userId.trim() !== ''
  const hasVisitor = options.visitorId !== undefined
  if (hasUser === hasVisitor) {
    throw new Error('Pass exactly one of --user-id and --visitor-id')
  }
  return hasUser
    ? { user_id: options.userId?.trim() }
    : { visitor_id: parsePositive(options.visitorId ?? '', '--visitor-id') }
}

/** `user_123 (ada@example.com)`, or `anonymous visitor 42`. */
export function personLabel(person: PersonSummary): string {
  const who = person.user_id ?? `anonymous visitor ${person.visitor_id ?? '?'}`
  return person.email ? `${who} (${person.email})` : who
}

/** One line per timeline entry, without colours. */
export function describeTimelineItem(item: TimelineItem): string {
  const d = item.detail
  let what: string
  switch (d.type) {
    case 'page_view':
      what = `viewed ${d.path}${d.starts_session ? ' (new session)' : ''}`
      break
    case 'custom_event':
      what = `event ${d.event_name}`
      break
    case 'conversion':
      what = `converted on ${d.goal_name} (goal ${d.goal_id})`
      break
    case 'survey_response':
      what = `answered survey ${d.survey_id ?? d.event_id}`
      break
    case 'flag_evaluation':
      what = `saw flag ${d.flag_key ?? '?'}${d.variant ? ` = ${d.variant}` : ''}`
      break
    case 'error':
      what = `hit ${d.exception_type}${d.message ? `: ${d.message}` : ''}`
      break
    case 'replay':
      what = `recorded replay ${d.replay_id}`
      break
    case 'email':
      what = `email "${d.subject}" ${d.status}`
      break
    case 'revenue': {
      const amount =
        d.amount_minor === null || d.amount_minor === undefined
          ? ''
          : ` ${d.amount_minor} ${d.currency ?? ''}`.trimEnd()
      what = `${d.provider} ${d.event_type}${amount}`
      break
    }
  }
  return `${item.at}  ${what}`
}

/** How the person arrived, in a few lines. */
export function describeFirstTouch(first: FirstTouch): string[] {
  const lines = [`First seen: ${first.first_seen} as visitor ${first.visitor_id}`]
  const source = [first.channel, first.referrer_hostname].filter(Boolean).join(' via ')
  if (source) lines.push(`Arrived from: ${source}`)
  const utm = [first.utm_source, first.utm_medium, first.utm_campaign].filter(Boolean)
  if (utm.length > 0) lines.push(`UTM: ${utm.join(' / ')}`)
  if (first.first_conversion) {
    const after =
      first.seconds_to_first_conversion === null || first.seconds_to_first_conversion === undefined
        ? ''
        : ` after ${Math.round(first.seconds_to_first_conversion / 60)} min`
    lines.push(`First conversion: ${first.first_conversion.goal_name}${after}`)
  }
  return lines
}

/** Each feature as `name: ready` or `name: reason (set up in the console at path)`. */
export function describeCapabilities(capabilities: InsightsCapabilities): string[] {
  return capabilities.features.map((f) => {
    if (f.configured) return `${f.feature}: ready`
    const why = f.reason ?? (f.supported_on_backend ? 'not set up' : 'not supported on this backend')
    return f.setup_path ? `${f.feature}: ${why} (set up in the console at ${f.setup_path})` : `${f.feature}: ${why}`
  })
}

/** One line on a deletion job: status, then what it removed so far. */
export function describeDeletion(deletion: PersonDeletionResponse): string {
  const done = `${deletion.visitors_deleted}/${deletion.visitors_requested} visitors, ${deletion.events_deleted} events, ${deletion.replays_deleted} replays`
  const error = deletion.last_error ? `; last error: ${deletion.last_error}` : ''
  return `#${deletion.id} ${deletion.status} (${deletion.subject_kind}): ${done}${error}`
}

interface ProjectOptions {
  project?: string
  json?: boolean
}

async function projectId(options: ProjectOptions): Promise<number> {
  await requireAuth()
  await setupClient()
  return (await resolveAnalyticsProject(options.project)).id
}

async function searchPersons(
  query: string,
  options: ProjectOptions & { field?: string; page?: string; pageSize?: string },
): Promise<void> {
  const field = options.field === undefined ? undefined : parseSearchField(options.field)
  const page = options.page === undefined ? undefined : parsePositive(options.page, '--page')
  const pageSize =
    options.pageSize === undefined ? undefined : parsePositive(options.pageSize, '--page-size', 100)
  const id = await projectId(options)
  const result = await withSpinner('Searching persons...', async () => {
    const { data, error } = await searchAnalyticsPersons({
      client,
      path: { project_id: id },
      query: { q: query, field, page, page_size: pageSize },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(result)
    return
  }
  header(`Persons matching "${query}" (${result.total})`)
  for (const person of result.persons) {
    info(
      `${personLabel(person)}  ${colors.muted(
        `${person.visitor_count} visitor(s), last seen ${person.last_seen}`,
      )}`,
    )
  }
  if (result.total_pages > result.page) {
    info(colors.muted(`Page ${result.page} of ${result.total_pages}; next: --page ${result.page + 1}`))
  }
  newline()
}

async function showPerson(
  options: ProjectOptions & { userId?: string; visitorId?: string },
): Promise<void> {
  const selector = personSelector(options)
  const id = await projectId(options)
  const profile = await withSpinner('Fetching person...', async () => {
    const { data, error } = await getAnalyticsPerson({
      client,
      path: { project_id: id },
      query: selector,
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(profile)
    return
  }
  header(personLabel(profile.person))
  keyValue('Name', profile.person.name)
  keyValue('Plan', profile.person.plan)
  keyValue('Customer', profile.person.customer_ref)
  keyValue('Last seen', profile.person.last_seen)
  for (const line of describeFirstTouch(profile.first_touch)) info(line)
  newline()
  header(`Devices (${profile.devices.length}${profile.devices_truncated ? '+' : ''})`)
  for (const device of profile.devices) {
    info(`visitor ${device.visitor_id}: ${device.label}, last seen ${device.last_seen}`)
  }
  newline()
}

async function personTimeline(
  options: ProjectOptions & {
    userId?: string
    visitorId?: string
    start?: string
    end?: string
    cursor?: string
    limit?: string
  },
): Promise<void> {
  const selector = personSelector(options)
  const limit = options.limit === undefined ? undefined : parsePositive(options.limit, '--limit', 100)
  const id = await projectId(options)
  const timeline = await withSpinner('Fetching timeline...', async () => {
    const { data, error } = await getAnalyticsPersonTimeline({
      client,
      path: { project_id: id },
      query: { ...selector, start: options.start, end: options.end, cursor: options.cursor, limit },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(timeline)
    return
  }
  header(`${personLabel(timeline.person)}: ${timeline.window_start} to ${timeline.window_end}`)
  for (const line of describeFirstTouch(timeline.first_touch)) info(line)
  newline()
  for (const item of timeline.items) info(describeTimelineItem(item))
  for (const source of timeline.unavailable_sources) warning(`${source.kind} left out: ${source.reason}`)
  if (timeline.next_cursor) info(colors.muted(`Older entries: --cursor ${timeline.next_cursor}`))
  newline()
}

async function unlinkVisitor(visitorId: string, options: ProjectOptions): Promise<void> {
  const visitor = parsePositive(visitorId, 'visitor id')
  const id = await projectId(options)
  const result = await withSpinner('Unlinking visitor...', async () => {
    const { data, error } = await unlinkAnalyticsVisitor({
      client,
      path: { project_id: id },
      body: { visitor_id: visitor },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(result)
    return
  }
  if (result.previous_user_id) {
    success(`Visitor ${result.visitor_id} no longer belongs to ${result.previous_user_id}`)
  } else {
    info(`Visitor ${result.visitor_id} was not identified; nothing changed`)
  }
}

async function deletePerson(
  options: ProjectOptions & { userId?: string; visitorId?: string; yes?: boolean },
): Promise<void> {
  const selector = personSelector(options)
  const id = await projectId(options)
  if (!options.yes) {
    const who = selector.user_id ? `every visitor identified as ${selector.user_id}` : `visitor ${selector.visitor_id}`
    warning(`This permanently deletes ${who}, with their events and session replays.`)
    const confirmed = await promptConfirm({ message: 'Delete this person?', default: false })
    if (!confirmed) {
      cancelled()
      return
    }
  }
  const deletion = await withSpinner('Requesting deletion...', async () => {
    const { data, error } = await deleteAnalyticsPerson({ client, path: { project_id: id }, body: selector })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(deletion)
    return
  }
  success(`Deletion #${deletion.id} queued`)
  info(describeDeletion(deletion))
  info(colors.muted(`Follow it with: temps analytics persons deletion ${deletion.id}`))
}

async function listDeletions(
  options: ProjectOptions & { page?: string; pageSize?: string },
): Promise<void> {
  const page = options.page === undefined ? undefined : parsePositive(options.page, '--page')
  const pageSize =
    options.pageSize === undefined ? undefined : parsePositive(options.pageSize, '--page-size', 100)
  const id = await projectId(options)
  const result = await withSpinner('Fetching deletions...', async () => {
    const { data, error } = await listAnalyticsPersonDeletions({
      client,
      path: { project_id: id },
      query: { page, page_size: pageSize },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(result)
    return
  }
  header(`Person deletions (${result.total})`)
  for (const deletion of result.deletions) info(describeDeletion(deletion))
  newline()
}

async function showDeletion(deletionId: string, options: ProjectOptions): Promise<void> {
  const deletion_id = parsePositive(deletionId, 'deletion id')
  const id = await projectId(options)
  const deletion = await withSpinner('Fetching deletion...', async () => {
    const { data, error } = await getAnalyticsPersonDeletion({
      client,
      path: { project_id: id, deletion_id },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(deletion)
    return
  }
  info(describeDeletion(deletion))
}

async function showCapabilities(options: ProjectOptions): Promise<void> {
  const id = await projectId(options)
  const capabilities = await withSpinner('Checking analytics capabilities...', async () => {
    const { data, error } = await getInsightsCapabilities({ client, path: { project_id: id } })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(capabilities)
    return
  }
  header('Analytics capabilities')
  keyValue('Events stored in', capabilities.events_backend)
  keyValue('Request logs stored in', capabilities.request_logs_backend)
  keyValue('Identity', capabilities.identity_mode)
  for (const line of describeCapabilities(capabilities)) info(line)
  newline()
}

export function registerAnalyticsPersonsCommands(analytics: Command): void {
  const persons = analytics
    .command('persons')
    .description('Find a person and read their profile and history across visitors')

  persons
    .command('search <query>')
    .description('Find persons by user id, email, name, plan or customer reference')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--field <field>', `One of ${SEARCH_FIELDS.join(', ')} (default any)`)
    .option('--page <n>', 'Page, from 1')
    .option('--page-size <n>', 'Results per page, 1 to 100 (default 20)')
    .option('--json', 'Output in JSON format')
    .action(searchPersons)

  persons
    .command('show')
    .description('Show a person: traits, devices and how they first arrived')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--user-id <id>', "The app's user id")
    .option('--visitor-id <id>', 'A visitor id, for a person who never identified')
    .option('--json', 'Output in JSON format')
    .action(showPerson)

  persons
    .command('timeline')
    .description('What a person did, newest first: pages, events, conversions, errors, emails, payments')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--user-id <id>', "The app's user id")
    .option('--visitor-id <id>', 'A visitor id, for a person who never identified')
    .option('--start <iso>', 'Window start (default 90 days before --end)')
    .option('--end <iso>', 'Window end (default now)')
    .option('--cursor <cursor>', 'Continue from a previous page')
    .option('--limit <n>', 'Entries per page, 1 to 100 (default 20)')
    .option('--json', 'Output in JSON format')
    .action(personTimeline)

  persons
    .command('unlink <visitor-id>')
    .description('Undo a wrong identify: the visitor stops belonging to the person it was identified as')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(unlinkVisitor)

  persons
    .command('delete')
    .description('Delete a person: every visitor of a user id, or one anonymous visitor, in the background')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--user-id <id>', "The app's user id")
    .option('--visitor-id <id>', 'One anonymous visitor')
    .option('-y, --yes', 'Skip confirmation')
    .option('--json', 'Output in JSON format')
    .action(deletePerson)

  persons
    .command('deletions')
    .description('List person deletion jobs, newest first')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--page <n>', 'Page, from 1')
    .option('--page-size <n>', 'Results per page, 1 to 100 (default 20)')
    .option('--json', 'Output in JSON format')
    .action(listDeletions)

  persons
    .command('deletion <deletion-id>')
    .description('Show one person deletion job: status and what it removed')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(showDeletion)

  analytics
    .command('capabilities')
    .description('Which analytics answers this project can give now, and what to set up for the rest')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(showCapabilities)
}
