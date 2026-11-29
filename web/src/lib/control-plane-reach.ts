// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Whether deployed containers can reach this Temps instance
 * (`GET /system/control-plane-reach`). Every deployment is given
 * `TEMPS_API_URL`, and its telemetry and error reports go to the same
 * address; when that address is unset or names "this machine", everything a
 * deployed app sends to Temps is lost in silence. These helpers decide what
 * the console says about it and where.
 */

import { z } from 'zod'
import type { ControlPlaneReachStatus } from '@/api/client'

/** Where the address deployed apps use to call Temps is edited. */
export const TEMPS_ADDRESS_SETTINGS_PATH = '/settings#external-url'

/**
 * How often an open console asks again whether apps reach Temps. The
 * monitor checks every minute while failing and every five while healthy.
 */
export const REACH_REFETCH_INTERVAL_MS = 2 * 60_000

type Reach = Pick<ControlPlaneReachStatus, 'state' | 'cause'>

/** The address itself cannot work: changing the external URL fixes it. */
export function addressNeedsSetting(reach: Reach | undefined): boolean {
  return reach?.state === 'not_reachable' && reach.cause === 'address'
}

/**
 * The app-wide banner is for an outage someone is in: Temps raises its
 * alarm once a deployed container is affected. Before anything is deployed
 * the same finding is a setup step, shown in the checklist and on the
 * settings page, never a banner on every page of a fresh install.
 */
export function showsReachBanner(
  reach: Pick<ControlPlaneReachStatus, 'state' | 'alarm_id'> | null | undefined,
  pathname: string
): boolean {
  if (!reach || reach.state !== 'not_reachable' || reach.alarm_id == null)
    return false
  // The settings page says the same next to the field that fixes it.
  return pathname !== '/settings'
}

/** `localStorage` key of "Not now" for one episode of the alarm. */
export function reachBannerDismissKey(alarmId: number): string {
  return `temps:control-plane-reach-dismissed:${alarmId}`
}

/** Whether `host` only ever means the machine a request starts on. */
export function namesThisMachine(host: string): boolean {
  const name = host
    .replace(/^\[|\]$/g, '')
    .replace(/\.$/, '')
    .toLowerCase()
  if (name === '::1' || name === '::') return true
  if (isThisMachineIpv4(name)) return true
  if (
    ['localhost', 'localho.st'].some(
      (base) => name === base || name.endsWith(`.${base}`)
    )
  ) {
    return true
  }
  // A wildcard DNS name answers with an address written in it:
  // `127-0-0-1.sslip.io` is 127.0.0.1, the name a local install is set up with.
  const written = addressesInName(name)
  return written.length > 0 && written.every(isThisMachineIpv4)
}

/**
 * The IPv4 addresses written in a wildcard DNS name: four numbers in a row
 * joined by the same separator, dots or dashes. A name with several
 * different addresses is answered by the provider's own precedence, so only
 * a name whose addresses agree is trusted.
 */
function addressesInName(name: string): string[] {
  const wildcard = /^(.+)\.(?:sslip|nip)\.io$/.exec(name)
  if (!wildcard) return []
  const labels = wildcard[1].split(/[.-]/)
  const separators = wildcard[1].replace(/[^.-]/g, '')
  const found: string[] = []
  for (let start = 0; start + 4 <= labels.length; start += 1) {
    const joins = separators.slice(start, start + 3)
    const numbers = labels.slice(start, start + 4)
    const sameSeparator = joins === joins[0].repeat(3)
    const octets = numbers.every(
      (label) => /^(0|[1-9]\d{0,2})$/.test(label) && Number(label) <= 255
    )
    if (sameSeparator && octets) found.push(numbers.join('.'))
  }
  return found
}

function isThisMachineIpv4(address: string): boolean {
  return address === '0.0.0.0' || /^127(\.\d{1,3}){3}$/.test(address)
}

/**
 * The address to offer for the external URL: the one this console is open
 * at, which at least one other machine demonstrably reaches. Empty when the
 * console itself is open at a name for this machine.
 */
export function suggestedExternalUrl(origin: string | undefined): string {
  if (!origin) return ''
  try {
    const url = new URL(origin)
    if (!/^https?:$/.test(url.protocol) || namesThisMachine(url.hostname))
      return ''
    return url.origin
  } catch {
    return ''
  }
}

export const externalUrlSchema = z.object({
  external_url: z
    .string()
    .trim()
    .min(1, 'Enter the address of this Temps instance')
    .refine((value) => /^https?:\/\//i.test(value), {
      message: 'Must start with http:// or https://',
    })
    .refine((value) => !/[#?]/.test(value), {
      message: 'Must not contain # or ? characters',
    })
    .refine((value) => URL.canParse(value), { message: 'Must be a valid URL' })
    .refine(
      (value) =>
        !URL.canParse(value) || !namesThisMachine(new URL(value).hostname),
      {
        message:
          'Inside a container this name is the container itself. Use this machine’s domain or LAN address.',
      }
    ),
})
export type ExternalUrlFormData = z.infer<typeof externalUrlSchema>
