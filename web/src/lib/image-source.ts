// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// What an environment's image source form holds, how it maps to the API, and
// how the state of the last scan reads.
import type {
  ImageSourceDeploymentResponse,
  ImageSourceResponse,
  PolicyKind,
  PutImageSourceRequest,
} from '@/api/client'
import { z } from 'zod'

export const POLICIES: {
  id: PolicyKind
  label: string
  description: string
}[] = [
  {
    id: 'tag',
    label: 'One tag',
    description: 'Redeploy when the tag points to a new image.',
  },
  {
    id: 'semver',
    label: 'Highest version',
    description: 'The newest version in a range, such as >=1.0.0, <2.0.0.',
  },
  {
    id: 'numerical',
    label: 'Highest number',
    description: 'For build numbers and timestamps.',
  },
  {
    id: 'alphabetical',
    label: 'Last in order',
    description: 'The last tag in alphabetical order, for sortable dates.',
  },
]

export const MIN_INTERVAL_SECONDS = 60
export const MAX_INTERVAL_SECONDS = 86400
export const DEFAULT_INTERVAL_SECONDS = 300

const INTERVALS: [number, string][] = [
  [60, 'Every minute'],
  [300, 'Every 5 minutes'],
  [900, 'Every 15 minutes'],
  [3600, 'Every hour'],
  [21600, 'Every 6 hours'],
  [86400, 'Every day'],
]

/**
 * The intervals the form offers. An interval set through the API that is not
 * one of them is offered too, so opening the form never changes it.
 */
export function intervalOptions(
  current: number
): { value: string; label: string }[] {
  const options = INTERVALS.map(([seconds, label]) => ({
    value: String(seconds),
    label,
  }))
  if (!INTERVALS.some(([seconds]) => seconds === current)) {
    options.push({ value: String(current), label: `Every ${current} seconds` })
    options.sort((a, b) => Number(a.value) - Number(b.value))
  }
  return options
}

// A tag follows the last `/`, a digest follows `@`. The colon of a registry
// port (`registry.example:5000/app`) comes before a `/` and is not a tag.
const HAS_TAG_OR_DIGEST = /@|:[^/]*$/

export const imageSourceSchema = z
  .object({
    image: z.string().trim().min(1, 'Enter the image to follow'),
    policy: z.enum(['tag', 'semver', 'alphabetical', 'numerical']),
    tag: z.string(),
    semverRange: z.string(),
    tagPattern: z.string(),
    intervalSeconds: z.string(),
    paused: z.boolean(),
  })
  .superRefine((values, ctx) => {
    if (HAS_TAG_OR_DIGEST.test(values.image.trim())) {
      ctx.addIssue({
        code: 'custom',
        path: ['image'],
        message: 'Leave the tag out; the policy picks it',
      })
    }
    if (values.policy === 'tag' && values.tag.trim() === '') {
      ctx.addIssue({
        code: 'custom',
        path: ['tag'],
        message: 'Enter the tag to follow',
      })
    }
    if (values.policy === 'semver' && values.semverRange.trim() === '') {
      ctx.addIssue({
        code: 'custom',
        path: ['semverRange'],
        message: 'Enter a version range, or * for any version',
      })
    }
  })

export type ImageSourceFormValues = z.infer<typeof imageSourceSchema>

export const EMPTY_IMAGE_SOURCE: ImageSourceFormValues = {
  image: '',
  policy: 'tag',
  tag: 'latest',
  semverRange: '',
  tagPattern: '',
  intervalSeconds: String(DEFAULT_INTERVAL_SECONDS),
  paused: false,
}

export function formValuesOf(
  source: ImageSourceResponse | null | undefined
): ImageSourceFormValues {
  if (!source) return EMPTY_IMAGE_SOURCE
  return {
    image: source.image,
    policy: source.policy,
    tag: source.tag ?? '',
    semverRange: source.semver_range ?? '',
    tagPattern: source.tag_pattern ?? '',
    intervalSeconds: String(source.interval_seconds),
    paused: source.paused,
  }
}

/** The `version` of an environment that follows nothing. */
export const NO_SOURCE_VERSION = 'none'

/**
 * The request for the form's values. Only the fields the chosen policy reads
 * are sent: the server refuses a tag with a version policy and a range or a
 * pattern with the tag policy, and a field hidden by a policy change may
 * still hold what was typed before.
 *
 * `version` is the saved source the form was loaded from. With it the server
 * applies the change only if that is still what is saved, so an edit made on
 * a page that is out of date is refused instead of replacing what somebody
 * else saved meanwhile. A first save sends `NO_SOURCE_VERSION`, and is
 * refused the same way when somebody created a source meanwhile.
 */
export function requestOf(
  values: ImageSourceFormValues,
  version?: string | null
): PutImageSourceRequest {
  const text = (value: string) => (value.trim() === '' ? null : value.trim())
  const followsOneTag = values.policy === 'tag'
  return {
    ...(version ? { version } : {}),
    image: values.image.trim(),
    policy: values.policy,
    tag: followsOneTag ? text(values.tag) : null,
    semver_range: values.policy === 'semver' ? text(values.semverRange) : null,
    tag_pattern: followsOneTag ? null : text(values.tagPattern),
    interval_seconds: Number(values.intervalSeconds),
    paused: values.paused,
  }
}

/**
 * Whether a write was refused because the image source is not the one the
 * page read any more: somebody changed, replaced or removed it meanwhile.
 * Nothing was written; the page has to read it again.
 */
export function isSourceChanged(error: unknown): boolean {
  if (!error || typeof error !== 'object') return false
  const problem = error as { status?: unknown; title?: unknown }
  return problem.status === 409 && problem.title === 'Image Source Changed'
}

/** What a saved source follows, in a few words: the image and how its tag is picked. */
export function describeFollowed(source: ImageSourceResponse): string {
  const pattern = source.tag_pattern
    ? `, tags matching ${source.tag_pattern}`
    : ''
  switch (source.policy) {
    case 'tag':
      return `${source.image}:${source.tag ?? ''}`
    case 'semver':
      return `${source.image}, highest version in ${source.semver_range ?? '*'}${pattern}`
    case 'numerical':
      return `${source.image}, highest number${pattern}`
    case 'alphabetical':
      return `${source.image}, last in order${pattern}`
  }
}

/** `sha256:` and the first 12 hex digits, enough to tell two images apart. */
export function shortDigest(digest: string): string {
  const [algorithm, hex] = digest.split(':', 2)
  return hex ? `${algorithm}:${hex.slice(0, 12)}` : digest.slice(0, 19)
}

export interface ScanSummary {
  tone: 'neutral' | 'ok' | 'warning' | 'error'
  text: string
}

/** How the last scan went, in one line. */
export function scanSummary(source: ImageSourceResponse): ScanSummary {
  switch (source.last_scan_status) {
    case 'ok':
      return {
        tone: 'ok',
        text:
          source.last_seen_tag && source.last_seen_digest
            ? `Found ${source.last_seen_tag} (${shortDigest(source.last_seen_digest)})`
            : 'The registry was read',
      }
    case 'no_match':
      return { tone: 'warning', text: 'No tag matches the policy' }
    case 'held':
      return {
        tone: 'warning',
        text: `Found ${source.last_seen_tag ?? 'an image'}, not deployed yet. ${source.last_scan_error ?? 'It is looked at again soon.'}`,
      }
    case 'failed': {
      const reason = source.last_scan_error ?? 'The scan failed'
      return {
        tone: 'error',
        text:
          source.consecutive_failures > 1
            ? `${reason} (${source.consecutive_failures} scans in a row)`
            : reason,
      }
    }
    default:
      return {
        tone: 'neutral',
        text: source.paused ? 'Not scanned yet' : 'First scan is on its way',
      }
  }
}

/** Whether Temps paused the source by itself because of a rollback. */
export function isPausedByRollback(
  source: ImageSourceResponse | null | undefined
): boolean {
  return source?.paused === true && source.pause_reason === 'rollback'
}

/**
 * How the deployment of the image that was asked for last went, or `null`
 * while there is none: it is still queued, or was not needed. The newest
 * deployment can be of an earlier image, and says nothing about this one.
 */
export function requestedOutcome(
  source: ImageSourceResponse
): ScanSummary | null {
  const deployment = source.last_deployment
  if (!deployment || deployment.digest !== source.last_attempted_digest) {
    return null
  }
  return {
    tone: deployment.state === 'failed' ? 'error' : 'neutral',
    text: `#${deployment.deployment_id} ${deployment.state}`,
  }
}

/** A deployment of the source in a few words: its number, tag and digest. */
export function describeDeployment(
  deployment: ImageSourceDeploymentResponse
): string {
  return [
    `#${deployment.deployment_id}`,
    deployment.tag,
    deployment.digest && shortDigest(deployment.digest),
  ]
    .filter(Boolean)
    .join(' ')
}

// How early a scan counts as due, and the longest the card goes without asking.
const DUE_SOON_MS = 20_000
const IDLE_MAX_MS = 5 * 60_000

/**
 * Whether a scan is due or about to be. A paused source is never due.
 */
export function scanIsDue(
  source: ImageSourceResponse | null | undefined,
  now: number = Date.now()
): boolean {
  if (!source || source.paused) return false
  return new Date(source.next_scan_at).getTime() <= now + DUE_SOON_MS
}

/** A scan that was due, remembered until its result arrives. */
export interface ScanWatch {
  /** `last_scan_at` when the scan was due; the result changes it. */
  lastScanAt: string | null
  /** When to stop waiting for a result that never came. */
  until: number
}

const POLL_MS = 5000
// The scanner picks a due source up within seconds and gives a scan a minute.
const RESULT_WAIT_MS = 90_000
/**
 * How long to wait before asking again when no scan is due: until the next
 * one is, and never longer than `IDLE_MAX_MS`, so a card left open follows
 * every scheduled scan and a source another person changed.
 */
function untilDue(source: ImageSourceResponse, now: number): number {
  const dueAt = new Date(source.next_scan_at).getTime()
  if (Number.isNaN(dueAt)) return IDLE_MAX_MS
  return Math.min(IDLE_MAX_MS, Math.max(POLL_MS, dueAt - now - DUE_SOON_MS))
}

/**
 * Whether the card should ask for the source again, and what to remember.
 *
 * The scanner moves `next_scan_at` ahead when it starts a scan, not when it
 * finishes, so "due" alone would stop the polling while the scan is still
 * running and its result would never be shown. A scan seen as due is
 * therefore watched until `last_scan_at` changes, or for a bounded time.
 * Between scans the card sleeps until the next one is due.
 */
export function nextPoll(
  source: ImageSourceResponse | null | undefined,
  watch: ScanWatch | null,
  now: number = Date.now()
): { interval: number | false; watch: ScanWatch | null } {
  if (!source || source.paused) return { interval: false, watch: null }
  const lastScanAt = source.last_scan_at ?? null
  if (scanIsDue(source, now)) {
    return {
      interval: POLL_MS,
      watch: { lastScanAt, until: now + RESULT_WAIT_MS },
    }
  }
  if (watch && watch.lastScanAt === lastScanAt && now < watch.until) {
    return { interval: POLL_MS, watch }
  }
  // Not `false`: the interval is only computed again when the query updates,
  // so stopping here would leave an open card on its first result for good.
  return { interval: untilDue(source, now), watch: null }
}
