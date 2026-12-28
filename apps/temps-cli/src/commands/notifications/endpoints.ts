// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps notifications` commands that map one to one onto an API operation, declared
 * as typed tables (see `src/lib/endpoint.ts`).
 */

import type { Command } from 'commander'
import {
  createCloudflareProvider,
  createNotificationEmailProvider,
  createWebhookProvider,
  getAccountEmailSetup,
  getNotificationDeliveryCoverage,
  revealNotificationProviderConfig,
  testNotificationRoute,
  updateCloudflareProvider,
  updateWebhookProvider,
} from '../../api/sdk.gen.js'
import type { AccountEmailSetupResponse } from '../../api/types.gen.js'
import { endpoint, topGroup } from '../../lib/endpoint.js'
import { info, keyValue, newline, success, warning } from '../../ui/output.js'
import { sanitizeTerminalText } from '../../ui/terminal.js'
import { accountEmailChoiceApplied } from './index.js'

/**
 * After `create-email-provider --[no-]use-for-account-email`: a server that
 * predates the choice creates the provider and ignores the flag, so check the
 * reply and say the provider exists either way.
 */
export function verifyCreatedAccountEmailChoice(reply: unknown, body: unknown): boolean {
  const requested = (body as { use_for_account_email?: unknown } | undefined)?.use_for_account_email
  if (typeof requested !== 'boolean') return true
  const created = (reply ?? {}) as { id?: unknown; name?: unknown }
  const outcome = `Email provider "${sanitizeTerminalText(created.name ?? '')}" (id ${sanitizeTerminalText(created.id ?? 'unknown')}) was created`
  return accountEmailChoiceApplied(outcome, requested, reply)
}

function isAccountEmailSetup(reply: unknown): reply is AccountEmailSetupResponse {
  return (
    typeof reply === 'object' &&
    reply !== null &&
    typeof (reply as AccountEmailSetupResponse).configured === 'boolean' &&
    Array.isArray((reply as AccountEmailSetupResponse).marked_providers)
  )
}

/**
 * Whether password reset and email verification mail is sent and, if not,
 * the one step that fixes it.
 */
export function renderAccountEmailSetup(reply: unknown): void {
  if (!isAccountEmailSetup(reply)) {
    info('No reply body.')
    return
  }
  const marked = reply.marked_providers
  if (reply.configured) {
    success('Account emails are sent (password reset and email verification)')
  } else {
    warning('Account emails are not sent (password reset and email verification)')
  }
  keyValue('Email providers', reply.email_providers)
  if (marked.length === 0) {
    keyValue('Marked for account emails', 'none')
  } else {
    newline()
    info('Marked for account emails:')
    for (const provider of marked) {
      info(`  ${sanitizeTerminalText(provider.name)} (id ${provider.id}): ${provider.enabled ? 'enabled' : 'disabled'}`)
    }
  }
  if (reply.configured) return
  newline()
  const disabled = marked.find((provider) => !provider.enabled)
  if (reply.email_providers === 0) {
    info('Add an email provider, then mark it: temps notifications create-email-provider --use-for-account-email ...')
  } else if (disabled) {
    info(`${sanitizeTerminalText(disabled.name)} is marked but disabled. Enable it: temps notifications update --id ${disabled.id} --enabled true`)
  } else {
    info('Mark an enabled email provider: temps notifications update --id <id> --use-for-account-email')
  }
}

export function registerNotificationsEndpoints(program: Command): void {
  const group = topGroup(program, 'notifications', "notifications")

  endpoint(group, createCloudflareProvider, {
    name: "create-cloudflare-provider",
    description: "Create a new Cloudflare Email Sending notification provider",
    body: {
      config: { kind: 'json!', help: "Configuration for a Cloudflare Email Sending notification provider" },
      enabled: 'bool',
      name: 'string!',
    },
  })

  endpoint(group, updateCloudflareProvider, {
    name: "update-cloudflare-provider",
    description: "Update a Cloudflare Email Sending notification provider",
    path: { id: 'int' },
    body: {
      config: { kind: 'json', help: "Replacement configuration; omit to keep the stored one" },
      enabled: 'bool',
      name: 'string',
    },
  })

  endpoint(group, createNotificationEmailProvider, {
    name: "create-email-provider",
    description: "Create a new Email notification provider",
    body: {
      config: { kind: 'json!', help: "Request-side SMTP config" },
      enabled: 'bool',
      name: 'string!',
      use_for_account_email: {
        kind: 'bool',
        help: "Send password reset and email verification through this provider (administrators only)",
      },
    },
    verify: verifyCreatedAccountEmailChoice,
  })

  endpoint(group, createWebhookProvider, {
    name: "create-webhook-provider",
    description: "Create a new Webhook notification provider",
    body: {
      config: { kind: 'json!', help: "Configuration for a generic webhook notification provider" },
      enabled: 'bool',
      name: 'string!',
    },
  })

  endpoint(group, updateWebhookProvider, {
    name: "update-webhook-provider",
    description: "Update a Webhook notification provider",
    path: { id: 'int' },
    body: {
      config: { kind: 'json', help: "Replacement configuration; omit to keep the stored one" },
      enabled: 'bool',
      name: 'string',
    },
  })

  endpoint(group, revealNotificationProviderConfig, {
    name: "reveal-provider-config",
    description: "Reveal notification provider config",
    path: { id: 'int', field: 'string' },
  })

  endpoint(group, getAccountEmailSetup, {
    name: "account-email",
    description: "Show which email provider sends password reset and verification emails, and what is missing",
    render: renderAccountEmailSetup,
  })

  endpoint(group, getNotificationDeliveryCoverage, {
    name: "routes get-delivery-coverage",
    description: "Check whether a notification of the given severity would be delivered",
    query: {
      severity: { kind: 'string!', help: "Severity of the notification to check: debug, info, warning, error, critical or emergency" },
      project_id: { kind: 'int', help: "Project the notification would be about; absent, it carries no project and routes filtered by project do not cover it" },
      environment_id: { kind: 'int', help: "Environment of the project the notification would be about" },
      without_environment: { kind: 'bool', help: "The notification carries no environment (a metric rule saved without one, a platform alarm), so routes narrowed to an environment do not cover it" },
      source: { kind: 'string', help: "Kind of notification: uptime, http_check, cron_monitor, error_tracking, metric_alert, deployment or platform" },
    },
  })

  endpoint(group, testNotificationRoute, {
    name: "routes test",
    description: "Send a test notification through a route to each of its providers",
    path: { id: 'int' },
  })
}
