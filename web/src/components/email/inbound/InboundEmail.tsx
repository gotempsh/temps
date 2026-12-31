// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { EmailDomainResponse } from '@/api/client'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Skeleton } from '@/components/ui/skeleton'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useQuery } from '@tanstack/react-query'
import { AlertCircle, ArrowRight, Inbox, Plus } from 'lucide-react'
import { useState } from 'react'
import { Link } from 'react-router'
import { fetchEmailDomains, fetchEmailProviders } from '../email-queries'
import { InboundAddresses, type AddressDraft } from './InboundAddresses'
import { InboundDomainCard } from './InboundDomainCard'
import { InboundHealthDialog } from './InboundHealthDialog'
import { InboundMessages } from './InboundMessages'
import { InboundSetupDialog } from './InboundSetupDialog'
import { receivableDomains } from './inbound-format'
import { fetchInboundDomains, inboundKeys } from './inbound-queries'
import { useAddressDomains } from './useAddressDomains'

/** The Inbound tab: receiving mail through AWS SES. */
export function InboundEmail() {
  const isAdmin = useIsInstanceAdmin()
  const [setupFor, setSetupFor] = useState<{
    id: number
    domain: string
  } | null>(null)
  const [healthFor, setHealthFor] = useState<{
    id: number
    domain: string
  } | null>(null)
  const [draft, setDraft] = useState<AddressDraft | null>(null)

  const inbound = useQuery({
    queryKey: inboundKeys.domains,
    queryFn: fetchInboundDomains,
  })
  const emailDomains = useQuery({
    queryKey: ['email-domains'],
    queryFn: fetchEmailDomains,
  })
  const providers = useQuery({
    queryKey: ['email-providers'],
    queryFn: fetchEmailProviders,
  })

  const sesProviderIds = new Set(
    (providers.data ?? [])
      .filter((provider) => provider.provider_type === 'ses')
      .map((provider) => provider.id)
  )
  const receiving = inbound.data ?? []
  const addressDomains = useAddressDomains(receiving)
  const candidates = receivableDomains(
    emailDomains.data ?? [],
    sesProviderIds,
    receiving
  )

  if (inbound.isPending || emailDomains.isPending || providers.isPending) {
    return (
      <div className="space-y-4">
        <Skeleton className="h-32 w-full rounded-lg" />
        <Skeleton className="h-48 w-full rounded-lg" />
      </div>
    )
  }
  if (inbound.isError) {
    return (
      <Alert variant="destructive">
        <AlertCircle className="h-4 w-4" />
        <AlertTitle>Could not load receiving domains</AlertTitle>
        <AlertDescription>{inbound.error.message}</AlertDescription>
      </Alert>
    )
  }

  return (
    <div className="space-y-10">
      {receiving.length === 0 ? (
        <Onboarding
          candidates={candidates}
          hasSesProvider={sesProviderIds.size > 0}
          onSetUp={setSetupFor}
        />
      ) : (
        <section className="space-y-4">
          <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
            <h2 className="text-base font-semibold">Receiving domains</h2>
            {isAdmin && candidates.length > 0 && (
              <SetUpAnother candidates={candidates} onSetUp={setSetupFor} />
            )}
          </div>
          <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
            {receiving.map((domain) => (
              <InboundDomainCard
                key={domain.id}
                domain={domain}
                onOpenHealth={() =>
                  setHealthFor({ id: domain.id, domain: domain.domain })
                }
                onCreateAddress={
                  addressDomains.available.some(
                    (available) => available.domain.id === domain.id
                  )
                    ? (inboundDomainId, localPart) =>
                        setDraft({ inboundDomainId, localPart })
                    : undefined
                }
              />
            ))}
          </div>
        </section>
      )}

      {receiving.length > 0 && (
        <>
          <section>
            <InboundAddresses
              domains={addressDomains}
              draft={draft}
              onDraftChange={setDraft}
            />
          </section>
          <section>
            <InboundMessages domains={receiving} />
          </section>
        </>
      )}

      <InboundSetupDialog
        emailDomain={setupFor}
        onOpenChange={(open) => !open && setSetupFor(null)}
      />
      <InboundHealthDialog
        domain={healthFor}
        onOpenChange={(open) => !open && setHealthFor(null)}
      />
    </div>
  )
}

/**
 * Shown until a domain receives: what receiving does, with an example, and
 * exactly what is missing.
 */
function Onboarding({
  candidates,
  hasSesProvider,
  onSetUp,
}: {
  candidates: EmailDomainResponse[]
  hasSesProvider: boolean
  onSetUp: (domain: { id: number; domain: string }) => void
}) {
  const isAdmin = useIsInstanceAdmin()
  return (
    <section className="space-y-4 rounded-lg border p-6">
      <div className="flex items-start gap-3">
        <Inbox className="mt-0.5 h-5 w-5 shrink-0 text-muted-foreground" />
        <div className="space-y-1">
          <h2 className="text-base font-semibold">Receive email</h2>
          <p className="text-sm text-muted-foreground">
            Mail to support@in.example.com is stored for a project and sent to
            its webhooks as email.received, through your own AWS SES account.
          </p>
        </div>
      </div>

      {candidates.length > 0 ? (
        <ul className="divide-y rounded-md border">
          {candidates.map((domain) => (
            <li
              key={domain.id}
              className="flex items-center justify-between gap-3 p-3"
            >
              <span className="min-w-0 font-mono text-sm [overflow-wrap:anywhere]">
                {domain.domain}
              </span>
              {isAdmin ? (
                <Button
                  size="sm"
                  onClick={() =>
                    onSetUp({ id: domain.id, domain: domain.domain })
                  }
                  title={`Preview receiving setup for ${domain.domain}`}
                >
                  Receive mail
                </Button>
              ) : (
                <span className="text-xs text-muted-foreground">
                  An instance administrator can set this up
                </span>
              )}
            </li>
          ))}
        </ul>
      ) : (
        <Alert>
          <AlertCircle className="h-4 w-4" />
          <AlertTitle>
            {hasSesProvider
              ? 'No verified SES domain to receive on'
              : 'No AWS SES provider is configured'}
          </AlertTitle>
          <AlertDescription className="space-y-2">
            <p>
              {hasSesProvider
                ? 'Receiving uses a domain verified on an SES provider. A subdomain such as in.example.com keeps your main inbox untouched.'
                : 'Receiving runs through an SES provider in a region where SES receives email (for example us-east-1).'}
            </p>
            <Button variant="outline" size="sm" asChild>
              <Link
                to={
                  hasSesProvider ? '/email/domains/new' : '/email/providers/new'
                }
              >
                {hasSesProvider ? 'Add domain' : 'Add provider'}
                <ArrowRight className="h-4 w-4" />
              </Link>
            </Button>
          </AlertDescription>
        </Alert>
      )}
    </section>
  )
}

function SetUpAnother({
  candidates,
  onSetUp,
}: {
  candidates: EmailDomainResponse[]
  onSetUp: (domain: { id: number; domain: string }) => void
}) {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button
          size="sm"
          variant="outline"
          title="Receive mail on another verified domain"
        >
          <Plus className="h-4 w-4" />
          Add domain
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end">
        {candidates.map((domain) => (
          <DropdownMenuItem
            key={domain.id}
            onSelect={() => onSetUp({ id: domain.id, domain: domain.domain })}
          >
            {domain.domain}
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
