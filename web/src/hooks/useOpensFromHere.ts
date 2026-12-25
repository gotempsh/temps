// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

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

/**
 * Whether an app's address opens from where the user sits. The server can
 * only check from itself; this asks the browser that will follow the link.
 * Any answer at all counts (the app's own errors are not about the
 * address), and nothing of it is read. `undefined` while it is not known.
 */
export function useOpensFromHere(url: string | null): boolean | undefined {
  const query = useQuery({
    queryKey: ['opens-from-here', url],
    enabled: url !== null && canAsk(url),
    queryFn: () => askBrowser(url ?? ''),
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
