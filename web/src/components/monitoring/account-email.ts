// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  AccountEmailSetupResponse,
  NotificationProviderResponse,
} from '@/api/client/types.gen'

/**
 * What the providers page says about password reset and email verification
 * mail. Read from the server's account email setup, which covers every
 * provider, never from the page of the list on screen.
 */
export type AccountEmailNoticeState =
  | { kind: 'configured' }
  /** No email provider exists, so one must be added first. */
  | { kind: 'no-email-provider' }
  /** A provider is marked but disabled: enabling it is the step left. */
  | { kind: 'marked-disabled'; providerName: string }
  /** Email providers exist, but none is marked. */
  | { kind: 'none-marked' }

export function accountEmailNoticeState(
  setup: Pick<
    AccountEmailSetupResponse,
    'configured' | 'email_providers' | 'marked_providers'
  >
): AccountEmailNoticeState {
  if (setup.configured) return { kind: 'configured' }
  if (setup.email_providers === 0) return { kind: 'no-email-provider' }
  const [marked] = setup.marked_providers
  if (marked) return { kind: 'marked-disabled', providerName: marked.name }
  return { kind: 'none-marked' }
}

type ProviderSummary = Pick<
  NotificationProviderResponse,
  'name' | 'provider_type' | 'enabled' | 'use_for_account_email'
>

export function canCarryAccountEmail(
  provider: Pick<ProviderSummary, 'provider_type'>
): boolean {
  return provider.provider_type === 'email'
}

/** Marked for account emails, but sends none until it is enabled. */
export function isMarkedButDisabled(provider: ProviderSummary): boolean {
  return (
    canCarryAccountEmail(provider) &&
    provider.use_for_account_email &&
    !provider.enabled
  )
}

/** What a marked but disabled provider still needs. */
export function markedButDisabledMessage(name: string): string {
  return `${name} is marked for account emails but is disabled. Enable it to send password reset and verification emails.`
}

/**
 * The toast after Account emails was switched on `provider`, as saved. Only
 * an enabled provider sends mail, so a disabled one says what is left.
 */
export function accountEmailToggleMessage(provider: ProviderSummary): {
  tone: 'success' | 'warning'
  message: string
} {
  if (!provider.use_for_account_email) {
    return {
      tone: 'success',
      message: `${provider.name} no longer sends account emails`,
    }
  }
  if (!provider.enabled) {
    return { tone: 'warning', message: markedButDisabledMessage(provider.name) }
  }
  return {
    tone: 'success',
    message: `${provider.name} now sends password reset and verification emails`,
  }
}

/** Why a member cannot pick Email when adding a provider. */
export const EMAIL_PROVIDER_ADD_ADMIN_ONLY =
  'Only administrators can add email providers'

/** Why a member's controls on an email provider are off. */
export const EMAIL_PROVIDER_ADMIN_ONLY =
  'Only administrators can change email providers'

/**
 * Whether the viewer can change, test or enable `provider`. Email providers
 * can carry password reset mail, so the server lets only instance
 * administrators touch them; other types keep their usual permissions.
 */
export function canChangeProvider(
  provider: Pick<NotificationProviderResponse, 'provider_type'>,
  isInstanceAdmin: boolean
): boolean {
  return isInstanceAdmin || !canCarryAccountEmail(provider)
}
