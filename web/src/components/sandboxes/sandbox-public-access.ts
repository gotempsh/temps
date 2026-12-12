// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'

/**
 * Server limits and pattern rules, mirrored so bad input never reaches the
 * network. `crates/temps-workload/src/public_access.rs` is the authority:
 * it validates again and is the only thing the proxy trusts.
 */
export const MAX_PUBLIC_RULES = 20
export const MAX_PUBLIC_PATHS_PER_RULE = 20
export const MAX_PUBLIC_PATH_LEN = 256

/** Why one path pattern cannot be used, or `null` when it can. */
export function publicPathProblem(path: string): string | null {
  const value = path.trim()
  if (value.length === 0) return 'A path cannot be empty'
  if (value.length > MAX_PUBLIC_PATH_LEN)
    return `"${value}" is longer than ${MAX_PUBLIC_PATH_LEN} characters`
  if (!value.startsWith('/')) return `"${value}" must start with "/"`
  if (value.includes('%'))
    return `Write "${value}" decoded — the proxy matches decoded paths`
  if (value.includes('?') || value.includes('#'))
    return `"${value}" is a path, so it carries no "?" or "#"`
  if (/[\s\\]/.test(value))
    return `"${value}" cannot contain a space or a backslash`
  const body = value.endsWith('/*') ? value.slice(0, -2) : value
  if (body.includes('*'))
    return `In "${value}", "*" is only allowed as the last segment, written "/*"`
  const trimmed = body.replace(/\/+$/, '')
  if (trimmed.length === 0)
    return 'Leave the paths empty to make the whole port public'
  const segments = trimmed.split('/').slice(1)
  if (segments.some((segment) => segment.length === 0))
    return `"${value}" has an empty segment (a repeated "/")`
  if (segments.some((segment) => segment === '.' || segment === '..'))
    return `"${value}" cannot contain a "." or ".." segment`
  return null
}

/**
 * The paths typed one per line (commas also separate). An empty result
 * means the whole port, which is what the API expects as an omitted
 * `paths`.
 */
export function parsePublicPaths(text: string): {
  paths: string[]
  problem: string | null
} {
  const paths = text
    .split(/[\n,]/)
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0)
  if (paths.length > MAX_PUBLIC_PATHS_PER_RULE)
    return {
      paths,
      problem: `At most ${MAX_PUBLIC_PATHS_PER_RULE} paths per port`,
    }
  const problem = paths.map(publicPathProblem).find((p) => p !== null) ?? null
  return { paths, problem }
}

/** The body for one rule: no `paths` key at all means the whole port. */
export function toPublicRuleBody(
  port: number,
  paths: string[]
): { port: number; paths?: string[] } {
  return paths.length === 0 ? { port } : { port, paths }
}

/** What a rule makes public, in one short line. */
export function describePublicRule(paths: string[] | null | undefined): string {
  if (!paths || paths.length === 0) return 'Every path'
  return paths.join(', ')
}

export const publicRuleFormSchema = z.object({
  port: z
    .string()
    .min(1, 'Enter a port')
    .refine((value) => /^\d{1,5}$/.test(value), 'Ports are 1 to 65535')
    .refine((value) => {
      const port = Number(value)
      return port >= 1 && port <= 65535
    }, 'Ports are 1 to 65535'),
  // `superRefine`, not `refine`: the message is the specific reason the
  // path was refused, which the user needs in order to fix it.
  paths: z.string().superRefine((value, ctx) => {
    const { problem } = parsePublicPaths(value)
    if (problem !== null) {
      ctx.addIssue({ code: z.ZodIssueCode.custom, message: problem })
    }
  }),
})

export type PublicRuleFormValues = z.infer<typeof publicRuleFormSchema>
