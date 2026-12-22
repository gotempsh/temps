// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  approveApprovalRequestMutation,
  cancelApprovalRequestMutation,
  getApprovalsStatusOptions,
  listApprovalRequestsOptions,
  rejectApprovalRequestMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ApprovalRequestResponse,
  IssuedCredentialResponse,
} from '@/api/client/types.gen'
import { ApprovalReviewDialog } from '@/components/approvals/ApprovalReviewDialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { EmptyState } from '@/components/ui/empty-state'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import {
  APPROVAL_SETTINGS_PATH,
  approvalActionLabel,
  approvalDecisions,
  approvalRequesterKindLabel,
  approvalStatusBadge,
  reportApproveFailure,
} from '@/lib/approvals'
import { announceMutationFailure } from '@/lib/mutation-error-toast'
import type { ProblemDetails } from '@/api/client'
import {
  Callout,
  DataTable,
  fmtRelativeTime,
  PageHeader,
  useUrlState,
  type DataTableColumn,
} from '@temps-sdk/ds'
import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { Eye, UserCheck, X } from 'lucide-react'
import { useEffect, useState } from 'react'
import { Link } from 'react-router'
import { toast } from 'sonner'

type UrlKey = 'status' | 'page' | 'per_page' | 'project'

type StatusFilter = 'pending' | 'decided' | 'all'

const FILTERS: ReadonlyArray<{ value: StatusFilter; label: string }> = [
  { value: 'pending', label: 'Waiting' },
  { value: 'decided', label: 'Decided' },
  { value: 'all', label: 'All' },
]

const EMPTY_TITLE: Record<StatusFilter, string> = {
  pending: 'Nothing waits for approval',
  decided: 'No decided requests',
  all: 'No requests',
}

const EMPTY_COPY: Record<StatusFilter, string> = {
  pending:
    'A change that needs a second person is listed here until another administrator approves or rejects it.',
  decided: 'Approved, rejected, cancelled and expired requests are kept here.',
  all: 'No change has been sent for approval yet.',
}

const PAGE_SIZES = [10, 20, 50, 100] as const
const DEFAULT_PAGE_SIZE = 20

function positive(value: string | undefined, fallback: number) {
  const parsed = Number(value)
  return Number.isInteger(parsed) && parsed > 0 ? parsed : fallback
}

/** Who asked, and with what kind of credential. */
function Requester({ request }: { request: ApprovalRequestResponse }) {
  const person = request.requested_by
  return (
    <>
      <span className="[overflow-wrap:anywhere]">
        {person ? person.name || person.email : 'No account'}
      </span>
      <span className="block text-xs text-muted-foreground">
        {approvalRequesterKindLabel(request.requester_kind)} ·{' '}
        {fmtRelativeTime(request.created_at)}
      </span>
    </>
  )
}

/** What the change does, as the server summarised it when it was held. */
function Change({ request }: { request: ApprovalRequestResponse }) {
  return (
    <>
      <span className="font-medium [overflow-wrap:anywhere]">
        {request.summary}
      </span>
      <span className="block text-xs text-muted-foreground">
        #{request.id} · {approvalActionLabel(request.action)}
      </span>
      {request.details.length > 0 && (
        <dl className="mt-2 space-y-0.5 text-xs">
          {request.details.map((detail) => (
            <div key={detail.label} className="flex flex-wrap gap-x-2">
              <dt className="text-muted-foreground">{detail.label}</dt>
              <dd className="[overflow-wrap:anywhere]">{detail.value}</dd>
            </div>
          ))}
        </dl>
      )}
      {request.error && (
        <p className="mt-2 text-xs text-destructive [overflow-wrap:anywhere]">
          {request.error}
        </p>
      )}
    </>
  )
}

/** The state of a request, and who decided it. */
function State({ request }: { request: ApprovalRequestResponse }) {
  const badge = approvalStatusBadge(request.status)
  const decider = request.decided_by
  return (
    <>
      <Badge variant={badge.tone}>{badge.label}</Badge>
      <span className="mt-1 block text-xs text-muted-foreground">
        {request.status === 'pending'
          ? `Expires ${fmtRelativeTime(request.expires_at)}`
          : decider
            ? `${decider.name || decider.email}${
                request.decided_at
                  ? ` · ${fmtRelativeTime(request.decided_at)}`
                  : ''
              }`
            : request.finished_at
              ? fmtRelativeTime(request.finished_at)
              : ''}
      </span>
      {request.decision_note && (
        <span className="mt-1 block text-xs text-muted-foreground [overflow-wrap:anywhere]">
          “{request.decision_note}”
        </span>
      )}
    </>
  )
}

/**
 * Changes waiting for a second person (ADR-136), and the ones already
 * decided. An administrator other than the requester approves or rejects;
 * the requester can cancel. Route: /settings/approvals.
 */
export function ApprovalRequestsPage() {
  const { setBreadcrumbs } = useBreadcrumbs()
  const queryClient = useQueryClient()
  const url = useUrlState<UrlKey>()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const filter: StatusFilter =
    FILTERS.find((option) => option.value === url.state.status)?.value ??
    'pending'
  const requestedSize = positive(url.state.per_page, DEFAULT_PAGE_SIZE)
  const pageSize = (PAGE_SIZES as readonly number[]).includes(requestedSize)
    ? requestedSize
    : DEFAULT_PAGE_SIZE
  const page = positive(url.state.page, 1)
  // Set by a service's "changes wait for approval" banner.
  const projectId =
    url.state.project === undefined ? undefined : positive(url.state.project, 0)

  usePageTitle('Approvals')
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Approvals' },
    ])
  }, [setBreadcrumbs])

  const status = useQuery({ ...getApprovalsStatusOptions() })
  const requests = useQuery({
    ...listApprovalRequestsOptions({
      query: {
        status: filter,
        page,
        page_size: pageSize,
        project_id: projectId || undefined,
      },
    }),
    // The rows stay while the next page loads, so the table does not jump.
    placeholderData: keepPreviousData,
  })
  const total = requests.data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / pageSize))
  // Deciding the last row of the last page, or a stale `?page=`, points past
  // the end: go to the new last page.
  const pastEnd =
    requests.data !== undefined &&
    !requests.isPlaceholderData &&
    page > totalPages
  useEffect(() => {
    if (pastEnd) url.patch({ page: totalPages === 1 ? undefined : totalPages })
  }, [pastEnd, totalPages, url])

  const [reviewing, setReviewing] = useState<number | null>(null)
  // Dropped from memory as soon as the dialog goes away.
  const [issued, setIssued] = useState<IssuedCredentialResponse | null>(null)

  // An approved change has just run somewhere else in the console (a project
  // was created, a source changed), so everything shown may be stale.
  const refreshAll = () => queryClient.invalidateQueries()

  const approve = useMutation({
    ...approveApprovalRequestMutation(),
    meta: { errorTitle: 'Failed to approve the request' },
    onSuccess: (saved) => {
      setIssued(saved.issued_credential ?? null)
      if (!saved.issued_credential) setReviewing(null)
      if (saved.status === 'failed') {
        toast.error('Approved, but the change failed', {
          description: saved.error ?? undefined,
        })
      } else if (saved.status === 'interrupted') {
        toast.warning('Approved, but the outcome is unknown', {
          description: saved.error ?? undefined,
        })
      } else {
        toast.success(`Approved: ${saved.summary}`)
      }
      void refreshAll()
    },
    onError: (error, variables, _onMutateResult, context) => {
      // Approving needs a second factor verified in this session; the dialog
      // asks for it and then approves the same request. This handler replaces
      // the app-wide one, so every other refusal is announced here.
      reportApproveFailure(
        error,
        (failure) =>
          handleSensitiveActionError(failure, () => approve.mutate(variables)),
        (failure) =>
          announceMutationFailure(failure as unknown as ProblemDetails, context)
      )
    },
  })
  const reject = useMutation({
    ...rejectApprovalRequestMutation(),
    meta: { errorTitle: 'Failed to reject the request' },
    onSuccess: (saved) => {
      setReviewing(null)
      toast.success(`Rejected: ${saved.summary}`)
      void refreshAll()
    },
  })
  const cancel = useMutation({
    ...cancelApprovalRequestMutation(),
    meta: { errorTitle: 'Failed to cancel the request' },
    onSuccess: (saved) => {
      toast.success(`Cancelled: ${saved.summary}`)
      void refreshAll()
    },
  })
  const busy = (request: ApprovalRequestResponse) =>
    (approve.isPending && approve.variables?.path.id === request.id) ||
    (reject.isPending && reject.variables?.path.id === request.id) ||
    (cancel.isPending && cancel.variables?.path.id === request.id)

  const columns: DataTableColumn<ApprovalRequestResponse>[] = [
    {
      key: 'change',
      header: 'Change',
      className: 'max-w-md',
      render: (request) => (
        <>
          <Change request={request} />
          {/* The requester column is hidden when narrow; say it here. */}
          <span className="mt-2 block text-xs text-muted-foreground @xl:hidden">
            <Requester request={request} />
          </span>
        </>
      ),
    },
    {
      key: 'requester',
      header: 'Requested by',
      className: 'hidden @xl:table-cell',
      render: (request) => <Requester request={request} />,
    },
    {
      key: 'state',
      header: 'State',
      render: (request) => <State request={request} />,
    },
    {
      key: 'decision',
      header: 'Decision',
      className: 'text-right',
      render: (request) => (
        <div className="flex flex-wrap items-center justify-end gap-2">
          {approvalDecisions(request).rejectOnly && (
            <span
              className="text-xs text-muted-foreground"
              title="The credential that asked was revoked, or is a token Temps minted for a running workload, so nobody can approve this request"
            >
              Cannot be approved
            </span>
          )}
          {approvalDecisions(request).approve && (
            <Button
              type="button"
              size="sm"
              disabled={busy(request)}
              aria-label={`Review request ${request.id}`}
              onClick={() => setReviewing(request.id)}
            >
              <Eye className="h-4 w-4" />
              <span className="ml-1 max-sm:sr-only">Review</span>
            </Button>
          )}
          {approvalDecisions(request).reject && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={busy(request)}
              aria-label={`Reject request ${request.id}`}
              onClick={() =>
                reject.mutate({ path: { id: request.id }, body: {} })
              }
            >
              <X className="h-4 w-4" />
              <span className="ml-1 max-sm:sr-only">Reject</span>
            </Button>
          )}
          {request.can_cancel && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={busy(request)}
              aria-label={`Cancel request ${request.id}`}
              onClick={() => cancel.mutate({ path: { id: request.id } })}
            >
              Cancel
            </Button>
          )}
        </div>
      ),
    },
  ]

  const isLoading = requests.data === undefined && !requests.error
  const rows = requests.data?.items ?? []
  // Unknown while the status loads: say nothing rather than "off".
  const off = status.data !== undefined && !status.data.configured
  const settingsLink = status.data?.setup_path ?? APPROVAL_SETTINGS_PATH

  return (
    <div className="space-y-6">
      <PageHeader title="Approvals" />
      <div className="space-y-4">
        {off && rows.length > 0 && (
          <Callout tone="info" title="Approvals are off">
            No new change waits for a second person.{' '}
            <Link to={settingsLink} className="underline">
              Approval settings
            </Link>
          </Callout>
        )}
        <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
          <Select
            value={filter}
            onValueChange={(value) =>
              url.patch({
                status: value === 'pending' ? undefined : value,
                page: undefined,
              })
            }
          >
            <SelectTrigger
              className="w-full sm:w-40"
              aria-label="Show requests"
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {FILTERS.map((option) => (
                <SelectItem key={option.value} value={option.value}>
                  {option.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          {projectId ? (
            <Button
              type="button"
              variant="outline"
              size="sm"
              title="Show the requests about every service"
              onClick={() => url.patch({ project: undefined, page: undefined })}
            >
              <X className="h-4 w-4" />
              <span className="ml-1">All services</span>
            </Button>
          ) : null}
        </div>
        {requests.error ? (
          <ReadFailure
            resource="Approval requests"
            error={requests.error}
            cached={requests.data !== undefined}
            onRetry={() => requests.refetch()}
            retrying={requests.isFetching}
          />
        ) : null}
      </div>
      {!isLoading && rows.length === 0 ? (
        requests.error ? null : off ? (
          <EmptyState
            size="compact"
            icon={UserCheck}
            title="Approvals are off"
            description="Turned on, creating a project, changing a project’s repository or branch, letting a project skip Compose security checks, deploying to, promoting into or rolling back a protected environment, and creating or taking over an account wait here until a second administrator approves them. For example, a deploy to production from a CI key does not start until someone signed in with a second factor approves it."
            action={
              <Button asChild>
                <Link to={settingsLink}>Approval settings</Link>
              </Button>
            }
          />
        ) : (
          <EmptyState
            size="compact"
            icon={UserCheck}
            title={EMPTY_TITLE[filter]}
            description={EMPTY_COPY[filter]}
          />
        )
      ) : (
        <DataTable
          columns={columns}
          rows={rows}
          rowKey={(request) => request.id}
          isLoading={isLoading}
          pagination={
            total > 0
              ? {
                  page: Math.min(page, totalPages),
                  pageSize,
                  total,
                  totalPages,
                  pageSizeOptions: PAGE_SIZES,
                  ariaLabel: 'Requests pagination',
                  pageSizeAriaLabel: 'Requests per page',
                  onPageChange: (next) =>
                    url.patch({ page: next === 1 ? undefined : next }),
                  onPageSizeChange: (next) =>
                    url.patch({
                      per_page: next === DEFAULT_PAGE_SIZE ? undefined : next,
                      page: undefined,
                    }),
                }
              : undefined
          }
        />
      )}
      <ApprovalReviewDialog
        requestId={reviewing}
        deciding={
          (approve.isPending && approve.variables?.path.id === reviewing) ||
          (reject.isPending && reject.variables?.path.id === reviewing)
        }
        issued={issued}
        onApprove={(id) => approve.mutate({ path: { id } })}
        onReject={(id) => reject.mutate({ path: { id }, body: {} })}
        onClose={() => {
          setReviewing(null)
          setIssued(null)
          // The answer to the approval holds the credential too.
          approve.reset()
        }}
      />
      {verificationDialog}
    </div>
  )
}
