// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

interface CloudSuppliedUrlNoteProps {
  /** The saved external URL. */
  current: string | null | undefined
  /** The one Temps Cloud last supplied to the control plane it hosts. */
  supplied: string | null | undefined
}

/**
 * Under the External URL field of a control plane Temps Cloud hosts: whether
 * the saved value is Cloud's, and how to switch between it and one's own.
 * Nothing on a self-hosted instance.
 */
export function CloudSuppliedUrlNote({
  current,
  supplied,
}: CloudSuppliedUrlNoteProps) {
  if (!supplied) return null
  return (
    <p className="mt-2 text-sm text-muted-foreground [overflow-wrap:anywhere]">
      {noteFor(current, supplied)}
    </p>
  )
}

function noteFor(current: string | null | undefined, supplied: string) {
  if (current === supplied) {
    return 'Managed by Temps Cloud. Save another URL to use your own instead.'
  }
  if (!current?.trim()) {
    return 'Not set. The address from Temps Cloud is filled in the next time this control plane connects.'
  }
  return 'You set this yourself. Clear it to use the address from Temps Cloud again; it is filled in the next time this control plane connects.'
}
