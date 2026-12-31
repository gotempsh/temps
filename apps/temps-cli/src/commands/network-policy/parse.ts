// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** Parse a positive integer id, naming the argument in the error. */
export function parseId(name: string, value: string): number {
  if (!/^\d+$/.test(value) || Number(value) <= 0) {
    throw new Error(`Invalid ${name} '${value}': expected a positive integer`)
  }
  return Number(value)
}
