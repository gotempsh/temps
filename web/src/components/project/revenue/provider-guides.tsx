// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReactNode } from 'react'

/** What to do in the provider's dashboard, one line per thing Temps shows. */
export interface ProviderGuide {
  /** Where to start, before anything Temps provides is needed. */
  start?: ReactNode
  events: ReactNode
  url: ReactNode
  secret: ReactNode
  secretPlaceholder?: string
}

/**
 * Labels as in Stripe's "Receive Stripe events in your webhook endpoint"
 * guide. Stripe asks for the events before the URL, and offers "Thin" payloads
 * first; Temps reads the object inside the event, which only "Snapshot"
 * payloads carry.
 */
const STRIPE_GUIDE: ProviderGuide = {
  start: (
    <>
      Open{' '}
      <a
        href="https://dashboard.stripe.com/webhooks"
        target="_blank"
        rel="noreferrer"
        className="underline underline-offset-2"
      >
        Webhooks in Stripe Workbench
      </a>{' '}
      and click <strong>Create an event destination</strong>. Select{' '}
      <strong>Your account</strong> and the <strong>Snapshot</strong> payload
      format.
    </>
  ),
  events: (
    <>
      Select these events, then <strong>Continue</strong> and choose{' '}
      <strong>Webhook endpoint</strong>.
    </>
  ),
  url: (
    <>
      Enter this as the <strong>Endpoint URL</strong> and create the
      destination.
    </>
  ),
  secret: (
    <>
      Click <strong>Reveal secret</strong> on the destination and paste it here.
    </>
  ),
  secretPlaceholder: 'whsec_...',
}

const GUIDES: Record<string, ProviderGuide> = { stripe: STRIPE_GUIDE }

/** The guide for `provider`, generic when Temps has no specific one. */
export function providerGuide(
  provider: string,
  displayName: string
): ProviderGuide {
  return (
    GUIDES[provider] ?? {
      url: `Add a webhook endpoint with this URL in your ${displayName} dashboard.`,
      events: 'Subscribe it to these events.',
      secret: `Copy the signing secret ${displayName} shows and paste it here.`,
    }
  )
}
