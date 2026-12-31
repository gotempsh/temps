// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  applyInboundSetup,
  createInboundAddress,
  deleteInboundAddress,
  deleteInboundDomain,
  getInboundCapability,
  getInboundHealth,
  getInboundMessage,
  getInboundStats,
  getRoundTrip,
  listEmailDomainProjects,
  listInboundAddresses,
  listInboundDomains,
  listInboundMessages,
  listUnroutedMail,
  planInboundSetup,
  recheckInboundDomain,
  startRoundTrip,
  updateInboundAddress,
  updateInboundDomain,
  type CreateInboundAddressRequest,
  type DeleteInboundDomainResponse,
  type InboundAddressListResponse,
  type InboundAddressResponse,
  type InboundCapabilityResponse,
  type InboundDomainResponse,
  type InboundHealthResponse,
  type InboundMessageListResponse,
  type InboundMessageResponse,
  type InboundSetupPlanResponse,
  type InboundStatsResponse,
  type InboundVerdictFilter,
  type RoundTripResponse,
  type UnroutedMailListResponse,
  type UpdateInboundAddressRequest,
} from '@/api/client'
import { problemMessage } from '../sharedUtils'

export const inboundKeys = {
  all: ['email-inbound'] as const,
  capability: ['email-inbound', 'capability'] as const,
  domains: ['email-inbound', 'domains'] as const,
  health: (id: number) => ['email-inbound', 'health', id] as const,
  roundTrip: (id: number, probeId: string) =>
    ['email-inbound', 'round-trip', id, probeId] as const,
  unrouted: (id: number, page: number) =>
    ['email-inbound', 'unrouted', id, page] as const,
  addresses: (page: number) => ['email-inbound', 'addresses', page] as const,
  messages: (filters: MessageFilters) =>
    ['email-inbound', 'messages', filters] as const,
  message: (id: string) => ['email-inbound', 'message', id] as const,
  stats: (filters: StatsFilters) =>
    ['email-inbound', 'stats', filters] as const,
}

export interface StatsFilters {
  inbound_domain_id?: number
  days: number
}

export interface MessageFilters {
  inbound_domain_id?: number
  address_id?: number
  from?: string
  verdict?: InboundVerdictFilter
  page: number
  page_size: number
}

function unwrap<T>(
  response: { data?: T; error?: unknown },
  fallback: string
): T {
  if (response.error !== undefined || response.data === undefined) {
    throw new Error(problemMessage(response.error, fallback))
  }
  return response.data
}

export async function fetchCapability(): Promise<InboundCapabilityResponse> {
  return unwrap(
    await getInboundCapability(),
    'Could not check whether receiving is set up'
  )
}

export async function fetchInboundDomains(): Promise<InboundDomainResponse[]> {
  return unwrap(await listInboundDomains(), 'Could not load receiving domains')
    .data
}

/** Projects an administrator linked to an email domain, as the viewer sees them. */
export async function fetchLinkedProjectIds(
  emailDomainId: number
): Promise<number[]> {
  return unwrap(
    await listEmailDomainProjects({ path: { id: emailDomainId } }),
    'Could not check which services may use this domain'
  ).map((project) => project.id)
}

export async function planSetup(
  emailDomainId: number
): Promise<InboundSetupPlanResponse> {
  return unwrap(
    await planInboundSetup({ body: { email_domain_id: emailDomainId } }),
    'Could not preview receiving setup'
  )
}

export async function applySetup(
  emailDomainId: number,
  retentionDays?: number
): Promise<InboundDomainResponse> {
  return unwrap(
    await applyInboundSetup({
      body: { email_domain_id: emailDomainId, retention_days: retentionDays },
    }),
    'Receiving setup failed'
  )
}

export async function recheckDomain(
  id: number
): Promise<InboundDomainResponse> {
  return unwrap(
    await recheckInboundDomain({ path: { id } }),
    'Could not check the receiving domain again'
  )
}

export async function setRetention(
  id: number,
  retentionDays: number
): Promise<InboundDomainResponse> {
  return unwrap(
    await updateInboundDomain({
      path: { id },
      body: { retention_days: retentionDays },
    }),
    'Could not change how long mail is kept'
  )
}

export async function removeDomain(
  id: number
): Promise<DeleteInboundDomainResponse> {
  return unwrap(
    await deleteInboundDomain({ path: { id } }),
    'Could not stop receiving on this domain'
  )
}

export async function fetchHealth(
  id: number,
  refresh: boolean
): Promise<InboundHealthResponse> {
  return unwrap(
    await getInboundHealth({ path: { id }, query: { refresh } }),
    'Could not check receiving health'
  )
}

export async function beginRoundTrip(id: number): Promise<RoundTripResponse> {
  return unwrap(
    await startRoundTrip({ path: { id } }),
    'Could not start the round-trip test'
  )
}

export async function fetchRoundTrip(
  id: number,
  probeId: string
): Promise<RoundTripResponse> {
  return unwrap(
    await getRoundTrip({ path: { id, probe_id: probeId } }),
    'Could not read the round-trip test'
  )
}

export async function fetchUnrouted(
  id: number,
  page: number
): Promise<UnroutedMailListResponse> {
  return unwrap(
    await listUnroutedMail({ path: { id }, query: { page, page_size: 10 } }),
    'Could not load unrouted mail'
  )
}

export async function fetchAddresses(
  page: number
): Promise<InboundAddressListResponse> {
  return unwrap(
    await listInboundAddresses({ query: { page, page_size: 20 } }),
    'Could not load receiving addresses'
  )
}

export async function addAddress(
  inboundDomainId: number,
  body: CreateInboundAddressRequest
): Promise<InboundAddressResponse> {
  return unwrap(
    await createInboundAddress({ path: { id: inboundDomainId }, body }),
    'Could not create the address'
  )
}

export async function changeAddress(
  id: number,
  body: UpdateInboundAddressRequest
): Promise<InboundAddressResponse> {
  return unwrap(
    await updateInboundAddress({ path: { id }, body }),
    'Could not update the address'
  )
}

export async function removeAddress(id: number): Promise<void> {
  const response = await deleteInboundAddress({ path: { id } })
  if (response.error !== undefined) {
    throw new Error(
      problemMessage(response.error, 'Could not delete the address')
    )
  }
}

export async function fetchMessages(
  filters: MessageFilters
): Promise<InboundMessageListResponse> {
  return unwrap(
    await listInboundMessages({ query: filters }),
    'Could not load received mail'
  )
}

export async function fetchMessage(
  id: string
): Promise<InboundMessageResponse> {
  return unwrap(
    await getInboundMessage({ path: { id } }),
    'Could not load the message'
  )
}

export async function fetchInboundStats(
  filters: StatsFilters
): Promise<InboundStatsResponse> {
  return unwrap(
    await getInboundStats({ query: filters }),
    'Could not load received-mail stats'
  )
}
