// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { z } from 'zod'

export const pluginPermissionValues = [
  'ai_generate',
  'projects_read',
  'environments_read',
  'deployments_read',
  'events_read',
  'api_read',
  'api_write',
] as const

/** The areas of Temps a permission to change can be narrowed to. */
export const pluginWriteAreaValues = [
  'projects',
  'environments',
  'deployments',
] as const

export type PluginWriteAreaValue = (typeof pluginWriteAreaValues)[number]

/** How many services a permission to change can be limited to. */
export const MAX_WRITE_SERVICES = 100

/** How many services one permission to read can be limited to. */
export const MAX_READ_SERVICES = 1000

/** A permission and the services it reaches; `null` is every service. */
const pluginPermissionScopeSchema = z.object({
  permission: z.string().min(1),
  project_ids: z
    .array(z.number().int().positive())
    .max(
      MAX_READ_SERVICES,
      `A permission can be limited to at most ${MAX_READ_SERVICES} services.`
    )
    .nullable(),
})

export type PluginPermissionScopeValue = z.infer<
  typeof pluginPermissionScopeSchema
>

const AI_CALLS_MESSAGE = 'Choose 0 to 10,000 AI calls per day.'
const AI_TOKENS_MESSAGE = 'Choose 1 to 4,096 output tokens per call.'

export const pluginGrantsSchema = z
  .object({
    permissions: z
      .array(z.enum(pluginPermissionValues))
      .max(pluginPermissionValues.length),
    ai_daily_call_limit: z
      .number(AI_CALLS_MESSAGE)
      .int(AI_CALLS_MESSAGE)
      .min(0, AI_CALLS_MESSAGE)
      .max(10000, AI_CALLS_MESSAGE),
    ai_max_output_tokens: z
      .number(AI_TOKENS_MESSAGE)
      .int(AI_TOKENS_MESSAGE)
      .min(1, AI_TOKENS_MESSAGE)
      .max(4096, AI_TOKENS_MESSAGE),
    /** What a plugin allowed to change things may change. Empty: nothing. */
    write_areas: z
      .array(z.enum(pluginWriteAreaValues))
      .max(pluginWriteAreaValues.length),
    /** The services its changes are limited to; `null` is every service. */
    write_project_ids: z
      .array(z.number().int().positive())
      .max(
        MAX_WRITE_SERVICES,
        `Changes can be limited to at most ${MAX_WRITE_SERVICES} services.`
      )
      .nullable(),
    /** The platform permissions it may read with, and where. */
    api_permissions: z.array(pluginPermissionScopeSchema),
    /** Where entries of `permissions` are limited to some services. */
    permission_projects: z.array(pluginPermissionScopeSchema),
  })
  .superRefine((value, context) => {
    for (const { permission, project_ids } of value.api_permissions)
      if (project_ids?.length === 0)
        context.addIssue({
          code: 'custom',
          path: ['api_permissions'],
          message: `Choose at least one service for “${pluginApiPermissionLabel(permission)}”, or turn it off.`,
        })
    for (const { permission, project_ids } of value.permission_projects)
      if (
        project_ids?.length === 0 &&
        isPluginPermission(permission) &&
        value.permissions.includes(permission)
      )
        context.addIssue({
          code: 'custom',
          path: ['permission_projects'],
          message: `Choose at least one service for “${pluginPermissionLabels[permission].label}”, or let it reach every service.`,
        })
    if (!value.permissions.includes('api_write')) return
    if (value.write_project_ids?.length === 0)
      context.addIssue({
        code: 'custom',
        path: ['write_project_ids'],
        message:
          'Choose at least one service, or let the plugin change every service.',
      })
  })

export type PluginGrantsValues = z.infer<typeof pluginGrantsSchema>

export function emptyPluginGrants(): PluginGrantsValues {
  return {
    permissions: [],
    ai_daily_call_limit: 100,
    ai_max_output_tokens: 1024,
    write_areas: [],
    write_project_ids: null,
    api_permissions: [],
    permission_projects: [],
  }
}

type PluginPermissionValue = (typeof pluginPermissionValues)[number]

function isPluginPermission(name: string): name is PluginPermissionValue {
  return (pluginPermissionValues as readonly string[]).includes(name)
}

/**
 * A platform permission as a person reads it: `vulnerability_scans:read` is
 * "Read vulnerability scans". The name of one that is not a plain read stays
 * as it is.
 */
export function pluginApiPermissionLabel(permission: string): string {
  const area = /^([a-z][a-z0-9_]*):read$/.exec(permission)?.[1]
  return area ? `Read ${area.replace(/_/g, ' ')}` : permission
}

/** A platform permission a plugin asks for, and whether it can be given. */
export type PluginApiPermissionRequest = {
  permission: string
  /** What the plugin says it needs it for. */
  reason: string
  kind: 'per_project' | 'whole_installation' | 'never' | 'unknown'
  unavailable_reason?: string | null
}

/** What is granted of what a plugin asks for, as the form holds it. */
export function grantedApiPermissions(
  requests: readonly (PluginApiPermissionRequest & {
    granted: boolean
    project_ids?: number[] | null
  })[]
): PluginPermissionScopeValue[] {
  return requests
    .filter((request) => request.granted)
    .map(({ permission, project_ids }) => ({
      permission,
      project_ids: project_ids ?? null,
    }))
}

/** `scopes` with `permission` reaching `projects`; `undefined` takes it out. */
export function withPermissionScope(
  scopes: readonly PluginPermissionScopeValue[],
  permission: string,
  projects: number[] | null | undefined
): PluginPermissionScopeValue[] {
  const entry =
    projects === undefined ? [] : [{ permission, project_ids: projects }]
  return scopes.some((scope) => scope.permission === permission)
    ? scopes.flatMap((scope) =>
        scope.permission === permission ? entry : [scope]
      )
    : [...scopes, ...entry]
}

/**
 * What is sent to the server: where a plugin may do something only means
 * something together with the permission to do it, so it is dropped without
 * it.
 */
export function pluginGrantsBody(
  values: PluginGrantsValues
): PluginGrantsValues {
  const body = {
    ...values,
    permission_projects: values.permission_projects.filter(
      ({ permission }) =>
        isPluginPermission(permission) &&
        values.permissions.includes(permission)
    ),
  }
  if (values.permissions.includes('api_write')) return body
  return { ...body, write_areas: [], write_project_ids: null }
}

/** Every message of a failed validation, in the order the form shows them. */
export function pluginGrantErrors(errors: unknown): string[] {
  if (typeof errors !== 'object' || errors === null) return []
  const messages = new Set<string>()
  const visit = (node: unknown) => {
    if (typeof node !== 'object' || node === null) return
    const message = (node as { message?: unknown }).message
    if (typeof message === 'string' && message !== '') messages.add(message)
    for (const [key, child] of Object.entries(node))
      if (key !== 'ref' && key !== 'message') visit(child)
  }
  visit(errors)
  return [...messages]
}

export const pluginWriteAreaLabels = {
  projects: {
    label: 'Services',
    description: 'Create, change and delete services.',
  },
  environments: {
    label: 'Environments',
    description: 'Create, change and delete environments.',
  },
  deployments: {
    label: 'Deployments',
    description: 'Start, cancel and roll back deployments.',
  },
} satisfies Record<PluginWriteAreaValue, { label: string; description: string }>

/** What the outbound profile of a plugin's service means, in a word. */
export function pluginOutboundLabel(profile: string): {
  label: string
  tone: 'open' | 'limited' | 'closed'
} {
  if (profile === 'none') return { label: 'No outbound access', tone: 'closed' }
  if (profile === 'restricted')
    return { label: 'Allowed destinations only', tone: 'limited' }
  return { label: 'Unrestricted', tone: 'open' }
}

export const pluginPermissionLabels = {
  ai_generate: {
    label: 'Use AI',
    description:
      'Send plugin content to the host’s configured AI provider. Subject to the limits below.',
  },
  projects_read: {
    label: 'Read services',
    description: 'Read service metadata.',
  },
  environments_read: {
    label: 'Read environments',
    description: 'Read environment metadata.',
  },
  deployments_read: {
    label: 'Read deployments',
    description: 'Read deployment metadata.',
  },
  api_read: {
    label: 'Read supported API resources',
    description:
      'Use supported API reads on behalf of an authenticated user, within that user’s permissions.',
  },
  events_read: {
    label: 'Receive platform events',
    description: 'Receive subscribed service, deployment, and domain events.',
  },
  api_write: {
    label: 'Change things in Temps',
    description:
      'Make changes on behalf of a signed-in user, within that user’s permissions and only in the areas and services chosen below. Does not grant AI or credential access.',
  },
} satisfies Record<
  PluginGrantsValues['permissions'][number],
  { label: string; description: string }
>

/** Author-declared catalog requirements; runtime authorization remains host-owned. */
export type PluginPermissionRequirement = {
  permission: string
  required: boolean
  reason: string
}
