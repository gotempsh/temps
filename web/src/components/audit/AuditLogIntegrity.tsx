// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect, useRef, useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import { Download, ShieldCheck } from 'lucide-react'
import {
  Button,
  Callout,
  CopyAction,
  HelpPopover,
  fmtDateTime,
  fmtNumber,
} from '@temps-sdk/ds'
import { verifyAuditChain, type AuditChainProblemResponse } from '@/api/client'
import { getErrorMessage } from '@/utils/errorHandling'
import {
  exportUrl,
  verificationHeadline,
  verificationNotes,
  verifyAuditLog,
  type AuditLogVerification,
} from './audit-chain'

/** Runs the check page by page; leaving the page stops it. */
function useAuditLogVerification() {
  const running = useRef<AbortController | null>(null)
  const [checked, setChecked] = useState(0)
  useEffect(() => () => running.current?.abort(), [])
  const mutation = useMutation({
    mutationFn: () => {
      const controller = new AbortController()
      running.current = controller
      setChecked(0)
      return verifyAuditLog(async (query) => {
        const { data } = await verifyAuditChain({
          query,
          signal: controller.signal,
          throwOnError: true,
        })
        return data
      }, setChecked)
    },
    // The error is shown in place; without this it would also be a toast.
    onError: () => undefined,
  })
  return { ...mutation, checked }
}

/** Verify and export the whole log, with the result of the last check. */
export function AuditLogIntegrity() {
  const { mutate, data, error, isPending, checked } = useAuditLogVerification()
  return (
    <section aria-label="Audit log integrity" className="space-y-3">
      <div className="flex flex-wrap items-center gap-2">
        <Button
          variant="outline"
          size="sm"
          title="Check that no audit row was edited or removed"
          busy={isPending}
          busyLabel={
            checked > 0 ? `${fmtNumber(checked)} checked` : 'Verifying'
          }
          onClick={() => mutate()}
        >
          <ShieldCheck className="size-4" aria-hidden />
          Verify log
        </Button>
        <Button variant="outline" size="sm" asChild>
          <a
            href={exportUrl()}
            download
            title="Download every audit row with its chain, as JSON Lines"
          >
            <Download className="size-4" aria-hidden />
            Export
          </a>
        </Button>
        <HelpPopover label="What this check shows">
          <p>
            An audit row that was edited or removed after it was written. Each
            row is chained to the one before it.
          </p>
          <p>Compare an export kept on another machine with this log:</p>
          <p>
            <code className="[overflow-wrap:anywhere]">
              temps audit verify --against &lt;file&gt;
            </code>
          </p>
        </HelpPopover>
      </div>
      {error ? (
        <Callout tone="error" title="Could not check the audit log">
          {getErrorMessage(error, 'Try again.')}
        </Callout>
      ) : null}
      {data && !isPending ? <VerificationResult result={data} /> : null}
    </section>
  )
}

function VerificationResult({ result }: { result: AuditLogVerification }) {
  const notes = verificationNotes(result)
  const tone =
    result.status === 'broken'
      ? 'error'
      : result.status === 'not_started'
        ? 'info'
        : 'success'
  return (
    <Callout tone={tone} title={verificationHeadline(result)}>
      <div className="space-y-2">
        {result.firstProblem ? (
          <FirstProblem problem={result.firstProblem} />
        ) : null}
        {notes.map((note) => (
          <p key={note}>{note}</p>
        ))}
        {result.status === 'intact' ? (
          <p>
            A log rewritten with the encryption key, or restored from an older
            backup, only shows against an export kept elsewhere.
          </p>
        ) : null}
        {result.head ? (
          <div className="flex flex-wrap items-center gap-x-2">
            <span>Last entry {fmtNumber(result.head.seq)}</span>
            <code className="text-xs [overflow-wrap:anywhere]">
              {result.head.hash}
            </code>
            <CopyAction value={result.head.hash} label="Copy hash" />
          </div>
        ) : null}
      </div>
    </Callout>
  )
}

function FirstProblem({ problem }: { problem: AuditChainProblemResponse }) {
  const facts = [
    problem.seq != null ? `Entry ${fmtNumber(problem.seq)}` : null,
    problem.audit_log_id != null ? `Audit row ${problem.audit_log_id}` : null,
    problem.operation_type ?? null,
    problem.audit_date ? fmtDateTime(problem.audit_date) : null,
  ].filter((fact) => fact !== null)
  return (
    <div>
      <p className="text-foreground [overflow-wrap:anywhere]">
        First problem: {problem.detail}
      </p>
      {facts.length > 0 ? <p>{facts.join(' · ')}</p> : null}
    </div>
  )
}
