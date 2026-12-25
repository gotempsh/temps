// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The requests waiting for a second person, and the ones already decided. */
export const APPROVAL_REQUESTS_PATH = '/settings/approvals'

/** Where second-person approvals are turned on and tuned. */
export const APPROVAL_SETTINGS_PATH = '/settings/approvals/settings'

/** The requests about one project, as the project's banner links to them. */
export function approvalsForProjectPath(projectId: number): string {
  return `${APPROVAL_REQUESTS_PATH}?project=${projectId}`
}

/** The banner line on a project with changes waiting, or nothing. */
export function pendingApprovalsLine(total: number): string | undefined {
  if (!Number.isInteger(total) || total <= 0) return undefined
  return total === 1
    ? '1 change to this service waits for a second person’s approval'
    : `${total} changes to this service wait for a second person’s approval`
}

/** Ranges the server accepts, mirrored so the form says so before a save. */
export const APPROVER_MFA_MIN_AGE_HOURS = { min: 0, max: 8760, default: 24 }
export const REQUEST_TTL_HOURS = { min: 1, max: 720, default: 24 }

/**
 * What cannot be created while approvals are on: these paths create several
 * things at once or without a person's request, so they cannot be held for a
 * second person and are refused instead.
 */
export const REFUSED_WHILE_ON = [
  'Importing a workload',
  'Creating a multi-service project from a template',
  'Creating an AI application workspace',
  'Services a plugin provisions as projects',
  'Uploading source files or an image tarball to a protected environment',
  'Uploading source files to a project that has no source yet',
  'Creating a user with a password you chose',
  'Changing the mail server that sends sign-in and reset mail',
  'Changing the external URL',
] as const

type ProblemLike = {
  error_code?: unknown
  approval_request_id?: unknown
  detail?: unknown
  extensions?: Record<string, unknown>
}

function member(error: unknown, key: keyof ProblemLike): unknown {
  if (!error || typeof error !== 'object') return undefined
  const problem = error as ProblemLike
  const direct = problem[key]
  if (direct !== undefined) return direct
  return problem.extensions?.[key]
}

/** The change was recorded and waits for a second person; it has not run. */
export function isApprovalRequired(error: unknown): boolean {
  return member(error, 'error_code') === 'APPROVAL_REQUIRED'
}

/**
 * Wrap a gated mutation's own `onError`. The app-wide handler has already
 * announced a change held for a second person; a per-mutation handler that
 * also showed it as a failure would contradict that notice.
 */
export function unlessHeldForApproval<E, Rest extends unknown[]>(
  handler: (error: E, ...rest: Rest) => void
): (error: E, ...rest: Rest) => void {
  return (error, ...rest) => {
    if (isApprovalRequired(error)) return
    handler(error, ...rest)
  }
}

/**
 * A failed approve: the verification dialog takes the errors that ask for a
 * fresh second factor; every other refusal (a factor enrolled too recently,
 * a request that changed, a network failure) is announced, never silent.
 */
export function reportApproveFailure<E>(
  error: E,
  verify: (error: E) => boolean,
  announce: (error: E) => void
): void {
  if (!verify(error)) announce(error)
}

/**
 * The change needs a second person, but this path cannot hold a request for
 * one. Nothing was recorded.
 */
export function isApprovalNotAvailable(error: unknown): boolean {
  return member(error, 'error_code') === 'APPROVAL_NOT_AVAILABLE'
}

/** The id of the request a held change was recorded as. */
export function approvalRequestId(error: unknown): number | undefined {
  const id = member(error, 'approval_request_id')
  return typeof id === 'number' && Number.isInteger(id) ? id : undefined
}

/** The generated SDK's ids for the approvals reads (`queryKey[0]._id`). */
const APPROVAL_QUERY_IDS = new Set([
  'getApprovalsStatus',
  'listApprovalRequests',
  'getApprovalRequest',
])

/**
 * Whether a TanStack Query key belongs to an approvals read, so a held change
 * can refresh the lists and counts that show it.
 */
export function isApprovalsQuery(queryKey: readonly unknown[]): boolean {
  const first = queryKey[0]
  if (!first || typeof first !== 'object') return false
  const id = (first as { _id?: unknown })._id
  return typeof id === 'string' && APPROVAL_QUERY_IDS.has(id)
}

export interface ApprovalRequiredToast {
  title: string
  description: string
  actionLabel: string
  actionPath: string
}

/**
 * What to tell someone whose change was held. It is not a failure: the
 * change is recorded and runs when another administrator approves it.
 */
export function approvalRequiredToast(error: unknown): ApprovalRequiredToast {
  const id = approvalRequestId(error)
  return {
    title: 'Sent for approval',
    description:
      id === undefined
        ? 'Nothing changed yet. It runs when another administrator approves it.'
        : `Nothing changed yet. Request #${id} runs when another administrator approves it.`,
    actionLabel: 'View requests',
    actionPath: APPROVAL_REQUESTS_PATH,
  }
}

const ACTION_LABELS: Record<string, string> = {
  create_project: 'Create a project',
  change_project_source: 'Change a project’s source',
  update_compose_security_policy: 'Change Compose security checks',
  change_approval_settings: 'Change approval settings',
  deploy_to_protected_environment: 'Deploy to a protected environment',
  promote_to_protected_environment: 'Promote to a protected environment',
  rollback_protected_environment: 'Roll back a protected environment',
  unprotect_environment: 'Remove an environment’s protection',
  create_user: 'Create a user',
  restore_user: 'Restore a deleted user',
  assign_role: 'Give a user a role',
  change_user_email: 'Change a user’s email address',
  reset_user_password: 'Reset a user’s password',
  reset_user_mfa: 'Reset a user’s second factor',
  reset_user_sso_link: 'Reset a user’s single sign-on link',
  create_oidc_provider: 'Add a single sign-on provider',
  update_oidc_provider: 'Change a single sign-on provider',
  create_oidc_role_mapping: 'Add a single sign-on role rule',
  delete_oidc_role_mapping: 'Remove a single sign-on role rule',
  enable_cloud_console_access: 'Let Temps Cloud open this console',
}

/** A readable name for an action id; an unknown id is shown as words. */
export function approvalActionLabel(action: string): string {
  const known = ACTION_LABELS[action]
  if (known) return known
  const words = action.replace(/_/g, ' ').trim()
  return words === '' ? 'Change' : words[0].toUpperCase() + words.slice(1)
}

const REQUESTER_KINDS: Record<string, string> = {
  user_session: 'Signed in',
  api_key: 'API key',
  cli_token: 'CLI',
  deployment_token: 'Deployment token',
  unattended: 'Automated',
}

/** How the requester was signed in, for the person deciding. */
export function approvalRequesterKindLabel(kind: string): string {
  return REQUESTER_KINDS[kind] ?? kind.replace(/_/g, ' ')
}

/**
 * Which decisions the console offers on a request. Rejecting needs only
 * `can_decide`; approving also needs `can_approve`, which the server turns off
 * when the credential that asked was revoked or is a token Temps minted for a
 * workload. Such a request can still be rejected, so it need not wait out its
 * expiry; `rejectOnly` says why Approve is missing.
 */
export function approvalDecisions(request: {
  can_decide: boolean
  can_approve: boolean
}): { approve: boolean; reject: boolean; rejectOnly: boolean } {
  const approve = request.can_decide && request.can_approve
  return {
    approve,
    reject: request.can_decide,
    rejectOnly: request.can_decide && !approve,
  }
}

export type ApprovalStatusTone =
  'warning-subtle' | 'success-subtle' | 'destructive-subtle' | 'neutral-subtle'

const STATUS: Record<string, { label: string; tone: ApprovalStatusTone }> = {
  pending: { label: 'Waiting', tone: 'warning-subtle' },
  executing: { label: 'Running', tone: 'warning-subtle' },
  executed: { label: 'Approved', tone: 'success-subtle' },
  failed: { label: 'Failed', tone: 'destructive-subtle' },
  interrupted: { label: 'Outcome unknown', tone: 'warning-subtle' },
  rejected: { label: 'Rejected', tone: 'neutral-subtle' },
  cancelled: { label: 'Cancelled', tone: 'neutral-subtle' },
  expired: { label: 'Expired', tone: 'neutral-subtle' },
}

export function approvalStatusBadge(status: string): {
  label: string
  tone: ApprovalStatusTone
} {
  return STATUS[status] ?? { label: status, tone: 'neutral-subtle' }
}

/**
 * The count shown beside the Approvals entry: what waits for this person's
 * decision, or nothing when that is zero or they cannot decide.
 */
export function approvalsNavDetail(
  status: { configured: boolean; awaiting_my_decision: number } | undefined
): string | undefined {
  if (!status?.configured) return undefined
  if (status.awaiting_my_decision <= 0) return undefined
  return status.awaiting_my_decision > 99
    ? '99+'
    : String(status.awaiting_my_decision)
}
