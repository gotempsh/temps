// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { EmailDomainResponse, InboundDomainResponse } from '@/api/client'

/** Pure display helpers for receiving email. */

export type Tone = 'ok' | 'warn' | 'bad' | 'muted'

/** How an SES verdict (`PASS`, `FAIL`, `GRAY`, `PROCESSING_FAILED`) reads. */
export function verdictTone(verdict: string | null | undefined): Tone {
  switch ((verdict ?? '').toUpperCase()) {
    case 'PASS':
      return 'ok'
    case 'FAIL':
      return 'bad'
    case 'GRAY':
    case 'PROCESSING_FAILED':
      return 'warn'
    default:
      return 'muted'
  }
}

/** Whether a message failed a check that makes it suspicious. */
export function isSuspicious(message: {
  spam_verdict?: string | null
  virus_verdict?: string | null
  dmarc_verdict?: string | null
}): boolean {
  return [
    message.spam_verdict,
    message.virus_verdict,
    message.dmarc_verdict,
  ].some((verdict) => verdictTone(verdict) === 'bad')
}

export function healthTone(status: string): Tone {
  switch (status) {
    case 'pass':
      return 'ok'
    case 'warn':
      return 'warn'
    case 'fail':
      return 'bad'
    default:
      return 'muted'
  }
}

export const DOMAIN_STATUS_LABEL: Record<string, string> = {
  pending: 'Setting up',
  awaiting_rule: 'Rule needed',
  rule_blocked: 'Rule blocked',
  active: 'Receiving',
}

export function domainStatusTone(status: string): Tone {
  if (status === 'active') return 'ok'
  if (status === 'awaiting_rule' || status === 'rule_blocked') return 'warn'
  return 'muted'
}

/** `1234` → `1.2 s`, `420` → `420 ms`. */
export function formatLatency(ms: number | null | undefined): string {
  if (ms === null || ms === undefined) return '—'
  if (ms < 1000) return `${ms} ms`
  return `${(ms / 1000).toFixed(1)} s`
}

/** `1536` → `1.5 KB`. */
export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`
}

/** The sender as people read it: `Name <address>` or the address. */
export function senderLabel(message: {
  from_name?: string | null
  from_address: string
}): string {
  return message.from_name
    ? `${message.from_name} <${message.from_address}>`
    : message.from_address
}

/** Round-trip states that will not change any more. */
export function roundTripFinished(state: string): boolean {
  return state === 'received' || state === 'failed' || state === 'timed_out'
}

/**
 * The document an HTML body is shown in: inside a sandboxed frame with no
 * scripts, and with remote content blocked so opening a message does not
 * tell the sender it was read.
 */
export function sandboxedHtml(html: string): string {
  const policy =
    "default-src 'none'; img-src data: cid:; style-src 'unsafe-inline'; font-src data:"
  return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${policy}"><base target="_blank"></head><body>${html}</body></html>`
}

/**
 * Verified domains on an SES provider that do not receive yet: the ones
 * receiving can be set up on.
 */
export function receivableDomains(
  emailDomains: EmailDomainResponse[],
  sesProviderIds: Set<number>,
  receiving: InboundDomainResponse[]
): EmailDomainResponse[] {
  const taken = new Set(receiving.map((d) => d.email_domain_id))
  return emailDomains.filter(
    (domain) =>
      domain.status === 'verified' &&
      sesProviderIds.has(domain.provider_id) &&
      !taken.has(domain.id)
  )
}
