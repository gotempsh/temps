// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

interface CloudSuppliedUrlNoteProps {
  /** The saved external URL or preview domain. */
  current: string | null | undefined
  /** The one Temps Cloud last supplied to the control plane it hosts. */
  supplied: string | null | undefined
  /** What the field holds. */
  noun?: 'URL' | 'domain'
}

/** The preview domain of an installation where nobody chose one. */
const UNSET_PREVIEW_DOMAIN = 'localho.st'

/**
 * Under the External URL and Preview domain fields of a control plane Temps
 * Cloud hosts: whether the saved value is Cloud's, and how to switch between it
 * and one's own.
 * Nothing on a self-hosted instance.
 */
export function CloudSuppliedUrlNote({
  current,
  supplied,
  noun = 'URL',
}: CloudSuppliedUrlNoteProps) {
  if (!supplied) return null
  return (
    <p className="mt-2 text-sm text-muted-foreground [overflow-wrap:anywhere]">
      {noteFor(current, supplied, noun)}
    </p>
  )
}

function noteFor(
  current: string | null | undefined,
  supplied: string,
  noun: 'URL' | 'domain'
) {
  if (current === supplied) {
    return `Managed by Temps Cloud. Save another ${noun} to use your own instead.`
  }
  const value = current?.trim()
  if (!value || (noun === 'domain' && value === UNSET_PREVIEW_DOMAIN)) {
    return 'Not set. The address from Temps Cloud is filled in again by the next upgrade, or sooner if Temps Cloud restarts this control plane.'
  }
  return `You set this yourself. The address from Temps Cloud is ${supplied}.`
}
