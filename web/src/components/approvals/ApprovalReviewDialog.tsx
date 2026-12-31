// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getApprovalRequestOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  ApprovalRequestResponse,
  IssuedCredentialResponse,
} from '@/api/client/types.gen'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { approvalActionLabel, approvalDecisions } from '@/lib/approvals'
import { useQuery } from '@tanstack/react-query'
import { AlertTriangle, Check, Loader2, X } from 'lucide-react'

interface ApprovalReviewDialogProps {
  /** Request under review. `null` keeps the dialog closed. */
  requestId: number | null
  /** A decision on this request is on its way to the server. */
  deciding: boolean
  /** What the approved change made, shown once in place of the review. */
  issued: IssuedCredentialResponse | null
  onApprove: (id: number) => void
  onReject: (id: number) => void
  onClose: () => void
}

/** Name and value pairs, with the value on its own line when it is long. */
function Fields({
  rows,
}: {
  rows: ReadonlyArray<{ name: string; value: string; masked?: boolean }>
}) {
  return (
    <dl className="divide-y rounded-md border text-sm">
      {rows.map((row, index) => (
        <div key={`${row.name}:${index}`} className="space-y-0.5 px-3 py-2">
          <dt className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
            {row.name}
            {row.masked && ' · secret, hidden'}
          </dt>
          <dd className="whitespace-pre-wrap [overflow-wrap:anywhere]">
            {row.value === '' ? (
              <span className="text-muted-foreground">Empty</span>
            ) : (
              row.value
            )}
          </dd>
        </div>
      ))}
    </dl>
  )
}

/** Everything the server says the request will do and sets. */
function Review({ request }: { request: ApprovalRequestResponse }) {
  const fields = request.request_fields ?? []
  return (
    <div className="space-y-4">
      {request.details.length > 0 && (
        <section className="space-y-2">
          <h3 className="text-sm font-medium">What it does</h3>
          <Fields
            rows={request.details.map((detail) => ({
              name: detail.label,
              value: detail.value,
            }))}
          />
        </section>
      )}
      <section className="space-y-2">
        <h3 className="text-sm font-medium">What the request sets</h3>
        <p className="font-mono text-xs text-muted-foreground [overflow-wrap:anywhere]">
          {request.request_method} {request.request_path}
        </p>
        {fields.length > 0 ? (
          <Fields rows={fields} />
        ) : (
          <p className="text-sm text-muted-foreground">
            It sends no fields of its own.
          </p>
        )}
      </section>
    </div>
  )
}

/**
 * Read a held change before deciding it (ADR-136). The list shows a summary;
 * this loads the whole request, which the server returns only to someone who
 * can decide it. Approve stays off until it has been read, so nobody approves
 * a change they were not shown.
 */
export function ApprovalReviewDialog({
  requestId,
  deciding,
  issued,
  onApprove,
  onReject,
  onClose,
}: ApprovalReviewDialogProps) {
  const query = useQuery({
    ...getApprovalRequestOptions({ path: { id: requestId ?? 0 } }),
    enabled: requestId !== null && issued === null,
    // It holds what the requester typed: read it again for every review and
    // keep nothing once the dialog is closed.
    staleTime: 0,
    gcTime: 0,
  })
  const request = query.data?.id === requestId ? query.data : undefined
  const decisions = request
    ? approvalDecisions(request)
    : { approve: false, reject: false, rejectOnly: false }
  const shown = decisions.approve && request?.request_fields !== undefined

  const close = () => {
    // An approval in flight may answer with a credential shown only once.
    if (deciding) return
    onClose()
  }

  return (
    <Dialog
      open={requestId !== null}
      onOpenChange={(open) => {
        if (!open) close()
      }}
    >
      <DialogContent
        className="sm:max-w-2xl"
        onInteractOutside={(event) => {
          if (issued || deciding) event.preventDefault()
        }}
        onEscapeKeyDown={(event) => {
          if (deciding) event.preventDefault()
        }}
      >
        {issued ? (
          <>
            <DialogHeader>
              <DialogTitle>{issued.label}</DialogTitle>
              <DialogDescription>
                The approved change made it. Give it to the account’s owner
                through a channel you trust, not to the person who asked.
              </DialogDescription>
            </DialogHeader>
            <div className="flex items-center gap-2 rounded-md border bg-muted/40 p-3">
              <code
                className="flex-1 select-all break-all font-mono text-sm"
                data-testid="issued-credential"
              >
                {issued.secret}
              </code>
              <CopyButton value={issued.secret} label="Copy" />
            </div>
            <Alert>
              <AlertTriangle className="h-4 w-4" />
              <AlertDescription>
                It is shown only once and cannot be read again. Copy it now.
              </AlertDescription>
            </Alert>
            <DialogFooter>
              <Button type="button" onClick={onClose}>
                Done
              </Button>
            </DialogFooter>
          </>
        ) : (
          <>
            <DialogHeader>
              <DialogTitle className="[overflow-wrap:anywhere]">
                {request ? request.summary : `Request #${requestId ?? ''}`}
              </DialogTitle>
              <DialogDescription>
                {request
                  ? `#${request.id} · ${approvalActionLabel(request.action)}`
                  : 'Read what will run before you decide.'}
              </DialogDescription>
            </DialogHeader>
            <div className="max-h-[60vh] overflow-y-auto">
              {query.error ? (
                <ReadFailure
                  resource="Approval request"
                  error={query.error}
                  cached={request !== undefined}
                  onRetry={() => query.refetch()}
                  retrying={query.isFetching}
                />
              ) : null}
              {request ? (
                <Review request={request} />
              ) : query.error ? null : (
                <div className="space-y-2">
                  <Skeleton className="h-4 w-32" />
                  <Skeleton className="h-24 w-full" />
                  <Skeleton className="h-4 w-40" />
                  <Skeleton className="h-24 w-full" />
                </div>
              )}
            </div>
            <DialogFooter>
              <Button
                type="button"
                variant="outline"
                disabled={deciding || !decisions.reject}
                onClick={() => {
                  if (requestId !== null) onReject(requestId)
                }}
              >
                <X className="h-4 w-4" />
                <span className="ml-1">Reject</span>
              </Button>
              <Button
                type="button"
                disabled={deciding || !shown || Boolean(query.error)}
                onClick={() => {
                  if (requestId !== null) onApprove(requestId)
                }}
              >
                {deciding ? (
                  <Loader2 className="h-4 w-4 animate-spin" />
                ) : (
                  <Check className="h-4 w-4" />
                )}
                <span className="ml-1">Approve</span>
              </Button>
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  )
}
