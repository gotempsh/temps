// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  dailyPoints,
  domainStatusTone,
  failedChecks,
  formatBytes,
  formatLatency,
  healthTone,
  isSuspicious,
  roundTripFinished,
  sandboxedHtml,
  senderLabel,
  verdictTone,
} from './inbound-format'

test('verdicts map to tones, case-insensitively', () => {
  expect(verdictTone('PASS')).toBe('ok')
  expect(verdictTone('fail')).toBe('bad')
  expect(verdictTone('GRAY')).toBe('warn')
  expect(verdictTone('PROCESSING_FAILED')).toBe('warn')
  expect(verdictTone(null)).toBe('muted')
})

test('a message is suspicious when any check failed', () => {
  expect(isSuspicious({ spam_verdict: 'PASS', dmarc_verdict: 'PASS' })).toBe(
    false
  )
  expect(isSuspicious({ dmarc_verdict: 'FAIL' })).toBe(true)
  expect(isSuspicious({ virus_verdict: 'FAIL' })).toBe(true)
  expect(isSuspicious({ spam_verdict: 'GRAY' })).toBe(false)
})

test('health and domain status tones', () => {
  expect(healthTone('pass')).toBe('ok')
  expect(healthTone('fail')).toBe('bad')
  expect(healthTone('unknown')).toBe('muted')
  expect(domainStatusTone('active')).toBe('ok')
  expect(domainStatusTone('awaiting_rule')).toBe('warn')
  expect(domainStatusTone('rule_blocked')).toBe('warn')
  expect(domainStatusTone('pending')).toBe('muted')
})

test('latency and sizes read naturally', () => {
  expect(formatLatency(420)).toBe('420 ms')
  expect(formatLatency(1234)).toBe('1.2 s')
  expect(formatLatency(null)).toBe('—')
  expect(formatBytes(512)).toBe('512 B')
  expect(formatBytes(1536)).toBe('1.5 KB')
  expect(formatBytes(3 * 1024 * 1024)).toBe('3.0 MB')
})

test('sender label and finished round trips', () => {
  expect(
    senderLabel({ from_name: 'Ada', from_address: 'ada@example.org' })
  ).toBe('Ada <ada@example.org>')
  expect(
    senderLabel({ from_name: null, from_address: 'ada@example.org' })
  ).toBe('ada@example.org')
  expect(roundTripFinished('waiting')).toBe(false)
  expect(roundTripFinished('timed_out')).toBe(true)
})

test('html bodies are wrapped with a policy that blocks remote content and scripts', () => {
  const doc = sandboxedHtml(
    '<img src="https://tracker.example.net/p.gif"><p>Hi</p>'
  )
  expect(doc).toContain("default-src 'none'")
  expect(doc).toContain('img-src data: cid:')
  expect(doc).not.toContain('script-src')
  expect(doc).toContain('<p>Hi</p>')
})

test('failedChecks names each failed check in order and ignores the rest', () => {
  expect(
    failedChecks({
      spam_verdict: 'GRAY',
      virus_verdict: null,
      dmarc_verdict: 'fail',
      spf_verdict: 'FAIL',
      dkim_verdict: 'PROCESSING_FAILED',
    })
  ).toEqual(['DMARC', 'SPF'])
  expect(failedChecks({})).toEqual([])
})

test('dailyPoints labels each day by its UTC date', () => {
  // Midnight UTC is the previous evening west of UTC.
  const [point] = dailyPoints([
    { day: '2026-12-01T00:00:00Z', received: 3, suspicious: 1 },
  ])
  expect(point).toEqual({ label: 'Dec 1', received: 3, suspicious: 1 })
})
