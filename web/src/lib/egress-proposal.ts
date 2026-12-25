// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { applyEgressProposal, getEgressProposal } from '@/api/client'
import type {
  ApplyEgressProposalResponse,
  DestinationToAllow,
  EgressProposal,
  ProposedDestination,
} from '@/api/client'

/** The most destinations the server takes in one request. */
export const MAX_APPLIED = 200

export const PROPOSAL_WINDOWS = [7, 14, 30] as const
export type ProposalWindow = (typeof PROPOSAL_WINDOWS)[number]
export const DEFAULT_WINDOW: ProposalWindow = 30

export function egressProposalKey(environmentId: number, days: number) {
  return ['network-policy', 'egress-proposal', environmentId, days] as const
}

export async function fetchEgressProposal(
  environmentId: number,
  days: number,
  signal?: AbortSignal
): Promise<EgressProposal> {
  const { data } = await getEgressProposal({
    path: { subject_kind: 'deployment', subject_id: environmentId },
    query: { days },
    signal,
    throwOnError: true,
  })
  return data
}

export async function allowDestinations(
  environmentId: number,
  destinations: DestinationToAllow[]
): Promise<ApplyEgressProposalResponse> {
  const { data } = await applyEgressProposal({
    path: { subject_kind: 'deployment', subject_id: environmentId },
    body: { destinations },
    throwOnError: true,
  })
  return data
}

/** Identifies a listed destination; the server lists each once. */
export function destinationKey(destination: ProposedDestination): string {
  return `${destination.host ?? ''}|${destination.address ?? ''}|${destination.port ?? ''}`
}

/** The `address|port` part of a {@link destinationKey}: what a rule is about. */
export function endpointOfKey(key: string): string {
  return key.split('|').slice(-2).join('|')
}

/** `api.example.com:443`, or the address when the app used no name. */
export function destinationName(destination: ProposedDestination): string {
  const address = destination.address?.includes(':')
    ? `[${destination.address}]`
    : destination.address
  const name = destination.host ?? address ?? 'unknown'
  return destination.port == null ? name : `${name}:${destination.port}`
}

/** Why a destination cannot be picked, or null when it can. */
export function unavailableReason(
  destination: ProposedDestination
): string | null {
  if (destination.already_allowed) return 'Allowed'
  if (destination.address == null || destination.port == null) {
    return 'No address recorded'
  }
  return null
}

/** The request for the picked destinations, each address and port once. */
export function toAllow(
  destinations: ProposedDestination[],
  picked: ReadonlySet<string>
): DestinationToAllow[] {
  const chosen = new Map<string, DestinationToAllow>()
  for (const destination of destinations) {
    const { address, port, host } = destination
    if (address == null || port == null) continue
    if (unavailableReason(destination) !== null) continue
    if (!picked.has(destinationKey(destination))) continue
    const key = `${address}|${port}`
    if (!chosen.has(key)) {
      chosen.set(key, { address, port, ...(host == null ? {} : { host }) })
    }
  }
  return [...chosen.values()]
}
