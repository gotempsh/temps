// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getEnvironment } from '@/api/client'
import { useQuery } from '@tanstack/react-query'

const TIMEOUT_MS = 6_000

/**
 * Whether this browser may ask at all: a page served over HTTPS is not
 * allowed to fetch a plain-HTTP address, though its links still open.
 */
export function canAsk(url: string, page: string = window.location.protocol) {
  return !(page === 'https:' && url.startsWith('http:'))
}

/**
 * Whether anything answers at `url`; `null` when this page's own security
 * policy kept the browser from asking, which says nothing about the address.
 */
export async function askBrowser(url: string): Promise<true | null> {
  let forbidden = false
  const address = new URL(url).href
  const onViolation = (event: SecurityPolicyViolationEvent) => {
    if (event.blockedURI && address.startsWith(event.blockedURI))
      forbidden = true
  }
  document.addEventListener('securitypolicyviolation', onViolation)
  try {
    await fetch(url, {
      mode: 'no-cors',
      credentials: 'omit',
      cache: 'no-store',
      referrerPolicy: 'no-referrer',
      signal: AbortSignal.timeout(TIMEOUT_MS),
    })
    return true
  } catch (error) {
    // The report of a blocked request arrives just after its failure.
    await new Promise((resolve) => setTimeout(resolve, 50))
    if (forbidden) return null
    throw error
  } finally {
    document.removeEventListener('securitypolicyviolation', onViolation)
  }
}

/** The environment an address belongs to. */
export interface AskedEnvironment {
  projectId: number
  environmentId: number
}

/**
 * Whether asking changes nothing: an environment that sleeps when idle wakes
 * for any request, this one included, and stays up longer for it. One whose
 * state cannot be read is left alone.
 */
async function mayAsk({ projectId, environmentId }: AskedEnvironment) {
  const { data } = await getEnvironment({
    path: { project_id: projectId, env_id: environmentId },
  })
  return data?.sleeping === false && !data.deployment_config?.onDemand
}

/**
 * Whether an app's address opens from where the user sits. The server can
 * only check from itself; this asks the browser that will follow the link.
 * Any answer at all counts (the app's own errors are not about the
 * address), and nothing of it is read. `undefined` while it is not known,
 * and for an app that sleeps when idle: only visitors keep it awake.
 */
export function useOpensFromHere(
  url: string | null,
  environment: AskedEnvironment
): boolean | undefined {
  const query = useQuery({
    queryKey: ['opens-from-here', url],
    enabled: url !== null && canAsk(url),
    queryFn: async () =>
      (await mayAsk(environment)) ? askBrowser(url ?? '') : null,
    // A route that was just published can take a moment.
    retry: 2,
    retryDelay: 1_000,
    staleTime: 60_000,
    refetchOnWindowFocus: true,
  })
  // A failed check keeps the answer of the one before it.
  if (query.isError) return false
  return query.data === true ? true : undefined
}
