// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { QueryClient } from '@tanstack/react-query'
import { z } from 'zod'
import type { StatusTone } from '@temps-sdk/ds'
import { listRegistryLoginsQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type {
  CreateRegistryLoginRequest,
  RegistryLoginResponse,
  UpdateRegistryLoginRequest,
} from '@/api/client/types.gen'

/** The most services one login can be limited to, as on the server. */
export const MAX_LOGIN_SERVICES = 500

/** How long before its expiry the server warns about a login. */
const NOTICE_MS = 7 * 24 * 60 * 60 * 1000

/**
 * Read the logins again after a change, and the platform settings with them:
 * one login has a copy there, so the revision of the settings moved too.
 */
export async function refreshRegistryLogins(client: QueryClient) {
  await Promise.all([
    client.invalidateQueries({ queryKey: listRegistryLoginsQueryKey() }),
    client.invalidateQueries({ queryKey: ['platform-settings'] }),
  ])
}

export function registryLoginSchema(login: RegistryLoginResponse | null) {
  return z
    .object({
      name: z.string(),
      registry: z.string().trim().min(1, 'Give the registry'),
      username: z.string().trim().min(1, 'Give the username'),
      password: z.string(),
      expires: z.string(),
      projectIds: z.array(z.number()).nullable(),
    })
    .superRefine((values, context) => {
      const stored =
        login !== null && values.registry.trim() === shownRegistry(login)
      if (values.password === '' && !stored) {
        context.addIssue({
          code: 'custom',
          path: ['password'],
          message: login
            ? 'Another registry needs the password again'
            : 'Give the password or access token',
        })
      }
      // A login whose services were all deleted stays limited to none.
      const none = login?.project_ids?.length === 0
      if (values.projectIds?.length === 0 && !none) {
        context.addIssue({
          code: 'custom',
          path: ['projectIds'],
          message: 'Choose at least one service',
        })
      }
    })
}

export type RegistryLoginValues = z.infer<
  ReturnType<typeof registryLoginSchema>
>

/** The registry as it is typed: `http://` marks one without TLS. */
export function shownRegistry(login: RegistryLoginResponse): string {
  return login.plain_http ? `http://${login.registry}` : login.registry
}

export function registryLoginValues(
  login: RegistryLoginResponse | null
): RegistryLoginValues {
  return {
    name: login?.name ?? '',
    registry: login ? shownRegistry(login) : '',
    username: login?.username ?? '',
    password: '',
    expires: login?.expires_at?.slice(0, 10) ?? '',
    projectIds: login?.project_ids ?? null,
  }
}

/**
 * `values` as an edit of `current` instead of `base`: a field that was not
 * touched takes what `current` has.
 */
export function rebasedValues(
  base: RegistryLoginResponse,
  current: RegistryLoginResponse,
  values: RegistryLoginValues
): RegistryLoginValues {
  const before = registryLoginValues(base)
  const now = registryLoginValues(current)
  const pick = <K extends keyof RegistryLoginValues>(key: K) =>
    JSON.stringify(values[key]) === JSON.stringify(before[key])
      ? now[key]
      : values[key]
  return {
    name: pick('name'),
    registry: pick('registry'),
    username: pick('username'),
    password: values.password,
    expires: pick('expires'),
    projectIds: pick('projectIds'),
  }
}

/** A date is the end of that day, in UTC. */
function expiry(day: string): string | null {
  return day === '' ? null : `${day}T23:59:59Z`
}

export function createBody(
  values: RegistryLoginValues
): CreateRegistryLoginRequest {
  return {
    name: values.name.trim() || undefined,
    registry: values.registry,
    username: values.username,
    password: values.password,
    expires_at: expiry(values.expires) ?? undefined,
    project_ids: values.projectIds ?? undefined,
  }
}

/** Only what was changed: an untouched expiry keeps its time of day. */
export function updateBody(
  login: RegistryLoginResponse,
  values: RegistryLoginValues
): UpdateRegistryLoginRequest {
  const before = registryLoginValues(login)
  const changed = <T>(is: T, was: T): T | undefined =>
    JSON.stringify(is) === JSON.stringify(was) ? undefined : is
  return {
    name: changed(values.name.trim() || values.registry, before.name),
    registry: changed(values.registry.trim(), before.registry),
    username: changed(values.username.trim(), before.username),
    password: values.password === '' ? undefined : values.password,
    expires_at:
      values.expires === before.expires ? undefined : expiry(values.expires),
    project_ids: changed(values.projectIds, before.projectIds),
    expected_revision: login.revision,
  }
}

/** What a login's row says about it, the most pressing first. */
export function registryLoginState(
  login: RegistryLoginResponse,
  now: number
): { tone: StatusTone; label: string } {
  if (!login.enabled) return { tone: 'idle', label: 'Off' }
  if (login.status === 'rejected') return { tone: 'error', label: 'Rejected' }
  if (login.expires_at) {
    const left = Date.parse(login.expires_at) - now
    if (left <= 0) return { tone: 'error', label: 'Expired' }
    if (left <= NOTICE_MS) return { tone: 'warn', label: 'Expires soon' }
  }
  switch (login.status) {
    case 'working':
      return { tone: 'ok', label: 'Working' }
    case 'unreachable':
      return { tone: 'warn', label: 'Not reachable' }
    case 'blocked':
      return { tone: 'idle', label: 'Private address' }
    case 'unchecked':
      return { tone: 'idle', label: 'Not checked' }
  }
}
