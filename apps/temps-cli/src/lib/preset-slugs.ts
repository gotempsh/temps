// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { listPresets } from '../api/sdk.gen.js'
import { client } from './api-client.js'

/** Preset slugs the server accepts (`GET /presets`), or null when it cannot be asked. */
export async function fetchPresetSlugs(): Promise<string[] | null> {
  try {
    const { data } = await listPresets({ client })
    const slugs = data?.presets?.map((p) => p.slug)
    return slugs && slugs.length > 0 ? slugs : null
  } catch {
    return null
  }
}

/**
 * An error message when `preset` is not one the server accepts, naming the
 * valid slugs; null when it is valid or the list is unavailable (the server
 * then stays the judge).
 */
export function unknownPresetMessage(preset: string, slugs: string[] | null): string | null {
  if (!slugs || slugs.includes(preset)) return null
  return `Unknown preset "${preset}". Available presets: ${slugs.join(', ')} (see \`temps presets list\`).`
}
