// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What a row of the sandbox list offers for a sandbox in `status`.
 *
 * The sandbox API reports a removal still in progress as `stopping`
 * (`removal_pending` inside Temps): the sandbox is gone for the user, so it
 * has no countdown and cannot be extended, but deleting it again retries the
 * removal at once instead of waiting for the next background pass.
 */
export function sandboxRowActions(status: string): {
  /** Show the idle countdown and the inline extend. */
  showCountdown: boolean
  /** Offer Delete (a retry while a removal is in progress). */
  canDelete: boolean
} {
  const destroyed = status === 'destroyed'
  const removing = status === 'stopping' || status === 'removal_pending'
  return {
    showCountdown: !destroyed && !removing,
    canDelete: !destroyed,
  }
}
