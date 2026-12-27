// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  accountEmailNoticeState,
  accountEmailToggleMessage,
  canCarryAccountEmail,
  canChangeProvider,
  isMarkedButDisabled,
} from './account-email'

const email = (name: string, enabled: boolean, marked: boolean) => ({
  name,
  provider_type: 'email',
  enabled,
  use_for_account_email: marked,
})

const setup = (
  email_providers: number,
  marked_providers: Array<{ id: number; name: string; enabled: boolean }>
) => ({
  configured: marked_providers.some((provider) => provider.enabled),
  email_providers,
  marked_providers,
})

describe('accountEmailNoticeState', () => {
  test('no email provider needs one added first', () => {
    expect(accountEmailNoticeState(setup(0, []))).toEqual({
      kind: 'no-email-provider',
    })
  })

  test('an unmarked email provider needs marking', () => {
    expect(accountEmailNoticeState(setup(1, []))).toEqual({
      kind: 'none-marked',
    })
  })

  test('a marked but disabled provider only needs enabling', () => {
    expect(
      accountEmailNoticeState(
        setup(2, [{ id: 7, name: 'Account mail', enabled: false }])
      )
    ).toEqual({ kind: 'marked-disabled', providerName: 'Account mail' })
  })

  test('an enabled marked provider is configured', () => {
    expect(
      accountEmailNoticeState(
        setup(2, [{ id: 7, name: 'Account mail', enabled: true }])
      )
    ).toEqual({ kind: 'configured' })
  })
})

describe('accountEmailToggleMessage', () => {
  test('marking an enabled provider says it now sends account emails', () => {
    expect(accountEmailToggleMessage(email('SMTP', true, true))).toEqual({
      tone: 'success',
      message: 'SMTP now sends password reset and verification emails',
    })
  })

  test('marking a disabled provider says it must be enabled', () => {
    expect(accountEmailToggleMessage(email('SMTP', false, true))).toEqual({
      tone: 'warning',
      message:
        'SMTP is marked for account emails but is disabled. Enable it to send password reset and verification emails.',
    })
  })

  test('unmarking says it no longer sends them', () => {
    expect(accountEmailToggleMessage(email('SMTP', false, false))).toEqual({
      tone: 'success',
      message: 'SMTP no longer sends account emails',
    })
  })
})

test('only a marked, disabled email provider is waiting to be enabled', () => {
  expect(isMarkedButDisabled(email('SMTP', false, true))).toBe(true)
  expect(isMarkedButDisabled(email('SMTP', true, true))).toBe(false)
  expect(isMarkedButDisabled(email('SMTP', false, false))).toBe(false)
})

test('only email providers can carry account email', () => {
  expect(canCarryAccountEmail(email('SMTP', true, false))).toBe(true)
  expect(canCarryAccountEmail({ provider_type: 'cloudflare' })).toBe(false)
})

describe('canChangeProvider', () => {
  test('only administrators change email providers', () => {
    expect(canChangeProvider({ provider_type: 'email' }, false)).toBe(false)
    expect(canChangeProvider({ provider_type: 'email' }, true)).toBe(true)
  })

  test('other provider types keep their usual permissions', () => {
    for (const provider_type of [
      'slack',
      'webhook',
      'telegram',
      'cloudflare',
    ]) {
      expect(canChangeProvider({ provider_type }, false)).toBe(true)
    }
  })
})
