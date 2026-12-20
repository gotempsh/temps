// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { Command } from 'commander'
import { percentOf, registerEmailInboundCommands, roundTripFinished, verdictOf, wholeId } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

const PLAN = {
  domain: 'mail.example.com',
  email_domain_id: 7,
  provider_id: 2,
  region: 'eu-west-1',
  rule_name: 'temps-inbound-7',
  rule_set: { kind: 'create_and_activate', name: null, existing_rules: [], rule_present: false },
  bucket: 'temps-inbound-000000000000-eu-west-1-7',
  topic_name: 'temps-email-inbound-7',
  webhook_url: 'https://temps.example.com/api/t/webhook/ses-inbound',
  changes: [{ action: 'create', resource: 'S3 bucket', name: 'temps-inbound-000000000000-eu-west-1-7' }],
  mx_record: { name: 'mail.example.com', record_type: 'MX', priority: 10, value: 'inbound-smtp.eu-west-1.amazonaws.com' },
  current_mx: [],
  warnings: [],
  blockers: [],
  iam_policy: '{}',
  existing: null,
}

const DOMAIN = {
  id: 3,
  email_domain_id: 7,
  provider_id: 2,
  domain: 'mail.example.com',
  region: 'eu-west-1',
  status: 'active',
  retention_days: 30,
  rule_name: 'temps-inbound-7',
  rule_set_owned_by_temps: true,
  mx_record: PLAN.mx_record,
  created_at: '2026-12-01T00:00:00Z',
  updated_at: '2026-12-01T00:00:00Z',
}

describe('setup', () => {
  test('plans first and applies only when confirmed', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'setup', '--email-domain-id', '7', '--retention-days', '14', '-y'],
      { 'POST /email-inbound/setup/plan': PLAN, 'POST /email-inbound/domains': DOMAIN },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['POST /email-inbound/setup/plan', 'POST /email-inbound/domains'])
    expect(run.bodies[1]?.body).toEqual({ email_domain_id: 7, retention_days: 14 })
  })

  test('a plan with blockers changes nothing in AWS', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'setup', '--email-domain-id', '7', '-y'],
      { 'POST /email-inbound/setup/plan': { ...PLAN, blockers: ['Temps has no public URL'] } },
    )
    expect(run.requests).toEqual(['POST /email-inbound/setup/plan'])
    expect(run.exitCode).not.toBe(0)
  })

  test('plan never applies', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'plan', '--email-domain-id', '7', '--json'],
      { 'POST /email-inbound/setup/plan': PLAN },
    )
    expect(run.requests).toEqual(['POST /email-inbound/setup/plan'])
    expect(JSON.parse(run.stdout).rule_name).toBe('temps-inbound-7')
  })
})

describe('addresses', () => {
  test('add routes the address to the chosen project and drops suspicious mail by default', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'addresses', 'add', '--domain-id', '3', '--local-part', 'support', '--project-id', '5'],
      {
        'POST /email-inbound/domains/3/addresses': {
          id: 9, inbound_domain_id: 3, local_part: 'support', address: 'support@mail.example.com',
          project_id: 5, deliver_suspicious: false, created_at: '', updated_at: '',
        },
      },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({ local_part: 'support', project_id: 5, name: null, deliver_suspicious: false })
  })

  test('update with nothing to change sends no request', async () => {
    const run = await runWithApi(registerEmailInboundCommands, ['email-inbound', 'addresses', 'update', '--id', '9'], {})
    expect(run.requests).toEqual([])
    expect(run.exitCode).not.toBe(0)
  })

  test('--no-deliver-suspicious sends false', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'addresses', 'update', '--id', '9', '--no-deliver-suspicious'],
      { 'PATCH /email-inbound/addresses/9': {} },
    )
    expect(run.bodies[0]?.body).toEqual({ name: null, deliver_suspicious: false })
  })

  test('list passes its filters and pagination', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'addresses', 'list', '--domain-id', '3', '--project-id', '5', '--page-size', '50', '--json'],
      { 'GET /email-inbound/addresses': { data: [], page: 1, page_size: 50, total: 0, total_pages: 0 } },
    )
    expect(run.requests).toEqual(['GET /email-inbound/addresses?inbound_domain_id=3&project_id=5&page=1&page_size=50'])
  })
})

describe('messages', () => {
  test('list --after catches up from a message and says how to continue', async () => {
    const summary = (id: string) => ({
      id, inbound_domain_id: 3, address_id: 4, project_id: 5, recipient: 'support@mail.example.com',
      plus_tag: null, from_address: 'someone@example.org', from_name: null, subject: 'Hi', size_bytes: 120,
      spam_verdict: 'PASS', virus_verdict: 'PASS', dmarc_verdict: 'PASS', received_at: '2026-12-01T00:00:00Z',
    })
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'messages', 'list', '--address-id', '4', '--after', 'm1', '--page-size', '1'],
      { 'GET /email-inbound/messages': { data: [summary('m2')], page: 1, page_size: 1, total: 2, total_pages: 2 } },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /email-inbound/messages?after=m1&address_id=4&page=1&page_size=1'])
    expect(run.stdout).toContain('--after m2')
  })

  test('show strips terminal control sequences from what a sender wrote', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'messages', 'show', '--id', 'b1a7'],
      {
        'GET /email-inbound/messages/b1a7': {
          id: 'b1a7', inbound_domain_id: 3, project_id: 5, recipient: 'support@mail.example.com',
          from_address: 'someone@example.org', from_name: null, subject: 'Hi\u001b]52;c;cGF5bG9hZA==\u0007 there',
          to: ['support@mail.example.com'], cc: [], received_at: '2026-12-01T00:00:00Z', size_bytes: 120,
          text_body: 'line one\n\u001b[2Jline two', html_body: null, body_truncated: false, attachments: [],
        },
      },
    )
    expect(run.error).toBeUndefined()
    expect(run.stdout).not.toContain('\u001b]52')
    expect(run.stdout).not.toContain('\u001b[2J')
    expect(run.stdout).toContain('Hi there')
    expect(run.stdout).toContain('line two')
  })
})

describe('stats', () => {
  const STATS = {
    since: '2026-11-17T00:00:00Z',
    days: 30,
    totals: { received: 200, suspicious: 12, spam: 9, virus: 1, dmarc_fail: 3, spf_fail: 4, dkim_fail: 1 },
    daily: [],
    senders: [
      { domain: 'bad.example\u001b[2J', received: 10, suspicious: 9, spf_fail: 4, dkim_fail: 0, dmarc_fail: 3 },
    ],
    unrouted: 5,
  }

  test('prints the counts, their share and the sender breakdown', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'stats', '--domain-id', '3', '--days', '7'],
      { 'GET /email-inbound/stats': STATS },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /email-inbound/stats?inbound_domain_id=3&days=7'])
    expect(run.stdout).toContain('12 (6%)')
    expect(run.stdout).toContain('bad.example')
    expect(run.stdout).not.toContain('\u001b[2J')
    expect(run.stdout).toContain('Unrouted')
  })

  test('an empty window says so', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'stats'],
      { 'GET /email-inbound/stats': { ...STATS, totals: { ...STATS.totals, received: 0 }, senders: [], unrouted: null } },
    )
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('No mail received in this window')
  })

  test('--verdict is validated and passed on', async () => {
    expect(verdictOf('DMARC-fail')).toBe('dmarc_fail')
    expect(verdictOf(undefined)).toBeUndefined()
    expect(() => verdictOf('junk')).toThrow('--verdict must be one of')
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'messages', 'list', '--verdict', 'suspicious'],
      { 'GET /email-inbound/messages': { data: [], page: 1, page_size: 20, total: 0, total_pages: 0 } },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests[0]).toContain('verdict=suspicious')
  })

  test('percentOf rounds and never hides a small share', () => {
    expect(percentOf(1, 1000)).toBe('<1%')
    expect(percentOf(0, 0)).toBe('0%')
    expect(percentOf(1, 3)).toBe('33%')
  })
})

describe('domains', () => {
  test('removing a domain says its received mail is deleted', () => {
    const program = new Command()
    registerEmailInboundCommands(program)
    const remove = program.commands
      .find((c) => c.name() === 'email-inbound')
      ?.commands.find((c) => c.name() === 'domains')
      ?.commands.find((c) => c.name() === 'remove')
    expect(remove?.description()).toContain('delete its addresses and received mail')
  })

  test('remove reports what was left in AWS', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'domains', 'remove', '--id', '3', '-y'],
      { 'DELETE /email-inbound/domains/3': { left_in_aws: ['S3 bucket temps-inbound-000000000000-eu-west-1-7'] } },
    )
    expect(run.error).toBeUndefined()
    expect(run.stdout + run.stderr).toContain('S3 bucket temps-inbound-000000000000-eu-west-1-7')
  })

  test('test --no-wait sends one probe and returns', async () => {
    const run = await runWithApi(
      registerEmailInboundCommands,
      ['email-inbound', 'domains', 'test', '--id', '3', '--no-wait', '--json'],
      {
        'POST /email-inbound/domains/3/round-trip': {
          id: 'p1', inbound_domain_id: 3, recipient: 'temps-probe@mail.example.com', state: 'waiting', detail: 'sent',
        },
      },
    )
    expect(run.requests).toEqual(['POST /email-inbound/domains/3/round-trip'])
  })

  test('ids must be positive whole numbers before any request', async () => {
    const run = await runWithApi(registerEmailInboundCommands, ['email-inbound', 'domains', 'show', '--id', 'mail'], {})
    expect(run.requests).toEqual([])
    expect(() => wholeId('0', '--id')).toThrow('--id must be a positive whole number')
  })

  test('only a waiting probe is unfinished', () => {
    expect(roundTripFinished({ state: 'waiting' })).toBe(false)
    expect(roundTripFinished({ state: 'timed_out' })).toBe(true)
  })
})
