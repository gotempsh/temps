// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * A service name for an image: its last path segment without the tag or
 * digest, as `ghcr.io/org/my_App:v1` → `my-app`. Empty when the reference
 * has nothing to name it by yet.
 */
export function serviceNameFromImage(reference: string): string {
  const path = reference.trim().split('@')[0]
  const last = path.slice(path.lastIndexOf('/') + 1).split(':')[0]
  return last
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 63)
}
