// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** An email is looked up by email, anything else by exact name. */
export function lookupQueryFor(who: string): { email?: string; name?: string } {
  const value = who.trim()
  return value.includes('@') ? { email: value } : { name: value }
}
