// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'

/** The same limit the settings API applies. */
const MAX_HOSTS = 100

/** The hostnames in a textarea, one per line or separated by commas. */
export function parseHostnames(text: string): string[] {
  return text
    .split(/[\n,]/)
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0)
}

function isHostname(entry: string): boolean {
  const host = entry.replace(/\.+$/, '')
  return (
    host.length <= 253 &&
    host
      .split('.')
      .every((label) => /^(?!-)[a-z0-9_-]{1,63}(?<!-)$/i.test(label))
  )
}

const hostnameListSchema = z
  .string()
  .transform(parseHostnames)
  .superRefine((hosts, context) => {
    const invalid = hosts.find((host) => !isHostname(host))
    if (invalid !== undefined) {
      context.addIssue({
        code: 'custom',
        message: `"${invalid}" is not a hostname. Leave out the scheme, port and path, and do not use wildcards.`,
      })
    } else if (hosts.length > MAX_HOSTS) {
      context.addIssue({
        code: 'custom',
        message: `At most ${MAX_HOSTS} hostnames are allowed`,
      })
    }
  })

/** react-hook-form `validate`: `true`, or the message to show by the field. */
export function validateHostnames(value: string): true | string {
  const result = hostnameListSchema.safeParse(value)
  return result.success || (result.error.issues[0]?.message ?? 'Invalid list')
}
