// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { Command } from 'commander'
import type { ApprovalSettingsResponse } from '../../api/types.gen.js'
import {
  decisionHint,
  formatPerson,
  parseBool,
  parseListStatus,
  parseNonNegativeInt,
  parsePositiveInt,
  registerApprovalsCommands,
  requestFieldLines,
  settingsUpdate,
  wantsJson,
} from './index.js'

const stored: ApprovalSettingsResponse = {
  enabled: false,
  approver_mfa_min_age_hours: 24,
  request_ttl_hours: 24,
  can_edit: true,
  other_eligible_approvers: 1,
}

describe('settingsUpdate', () => {
  test('changes only the flags given and keeps the stored rest', () => {
    expect(settingsUpdate(stored, { enabled: 'true' })).toEqual({
      enabled: true,
      approver_mfa_min_age_hours: 24,
      request_ttl_hours: 24,
    })
    expect(settingsUpdate(stored, { requestTtlHours: '6' })).toEqual({
      enabled: false,
      approver_mfa_min_age_hours: 24,
      request_ttl_hours: 6,
    })
    expect(settingsUpdate(stored, { approverMfaMinAgeHours: '48' })).toEqual({
      enabled: false,
      approver_mfa_min_age_hours: 48,
      request_ttl_hours: 24,
    })
  })

  test('refuses to send a change with nothing in it', () => {
    expect(() => settingsUpdate(stored, {})).toThrow('Nothing to change')
  })

  test('refuses a malformed flag and names it', () => {
    expect(() => settingsUpdate(stored, { enabled: 'yes' })).toThrow('--enabled')
    expect(() => settingsUpdate(stored, { requestTtlHours: '0' })).toThrow('--request-ttl-hours')
    expect(() => settingsUpdate(stored, { approverMfaMinAgeHours: '-1' })).toThrow(
      '--approver-mfa-min-age-hours',
    )
  })

  test('lets a second factor approve as soon as it is enrolled', () => {
    expect(settingsUpdate(stored, { approverMfaMinAgeHours: '0' })).toEqual({
      enabled: false,
      approver_mfa_min_age_hours: 0,
      request_ttl_hours: 24,
    })
  })
})

describe('flag parsing', () => {
  test('accepts the three list filters only', () => {
    expect(parseListStatus('pending')).toBe('pending')
    expect(parseListStatus('decided')).toBe('decided')
    expect(parseListStatus('all')).toBe('all')
    expect(() => parseListStatus('approved')).toThrow('pending, decided, all')
  })

  test('accepts positive whole numbers only', () => {
    expect(parsePositiveInt('12', '--id')).toBe(12)
    expect(() => parsePositiveInt('0', '--id')).toThrow('--id')
    expect(() => parsePositiveInt('1.5', '--id')).toThrow('--id')
    expect(() => parsePositiveInt('abc', '--id')).toThrow('--id')
  })

  test('accepts zero and positive whole numbers where zero means something', () => {
    expect(parseNonNegativeInt('0', '--hours')).toBe(0)
    expect(parseNonNegativeInt('48', '--hours')).toBe(48)
    expect(() => parseNonNegativeInt('-1', '--hours')).toThrow('--hours')
    expect(() => parseNonNegativeInt('', '--hours')).toThrow('--hours')
    expect(() => parseNonNegativeInt('2.5', '--hours')).toThrow('--hours')
  })

  test('accepts true and false only', () => {
    expect(parseBool('true', '--enabled')).toBe(true)
    expect(parseBool('false', '--enabled')).toBe(false)
    expect(() => parseBool('1', '--enabled')).toThrow('--enabled')
  })
})

describe('formatPerson', () => {
  test('prefers the name, then the email, then a dash', () => {
    expect(formatPerson({ id: 1, name: 'Ada', email: 'ada@example.com' })).toBe('Ada')
    expect(formatPerson({ id: 1, name: '', email: 'ada@example.com' })).toBe('ada@example.com')
    expect(formatPerson(null)).toBe('-')
  })
})

describe('requestFieldLines', () => {
  test('lists every field whole and marks the hidden ones', () => {
    expect(
      requestFieldLines({
        request_fields: [
          { name: 'command', value: '["sh","-c","x"]', masked: false },
          { name: 'environment.TOKEN', value: '***', masked: true },
        ],
      }),
    ).toEqual([
      ['command', '["sh","-c","x"]'],
      ['environment.TOKEN', '*** (secret, hidden)'],
    ])
  })

  test('is empty for someone who cannot decide', () => {
    expect(requestFieldLines({})).toEqual([])
  })
})

describe('the decision hint', () => {
  test('says where to approve or reject, or that only rejecting is left', () => {
    expect(decisionHint({ can_decide: true, can_approve: true })).toContain('Approve or reject')
    expect(decisionHint({ can_decide: true, can_approve: false })).toContain('cannot be approved')
    expect(decisionHint({ can_decide: false, can_approve: false })).toBeUndefined()
  })
})

describe('approvals settings set', () => {
  async function asksForJson(...flags: string[]): Promise<boolean> {
    const program = new Command()
    registerApprovalsCommands(program)
    const set = program.commands
      .find((command) => command.name() === 'approvals')
      ?.commands.find((command) => command.name() === 'settings')
      ?.commands.find((command) => command.name() === 'set')
    let json: boolean | undefined
    set?.action((_options, command: Command) => {
      json = wantsJson(command)
    })
    await program.parseAsync(['approvals', 'settings', 'set', ...flags], { from: 'user' })
    if (json === undefined) throw new Error('`approvals settings set` did not run')
    return json
  }

  test('answers in JSON when asked to, though its parent takes the same flag', async () => {
    expect(await asksForJson('--enabled', 'true', '--json')).toBe(true)
    expect(await asksForJson('--enabled', 'true')).toBe(false)
  })
})
