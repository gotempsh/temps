// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect, useSyncExternalStore } from 'react'

/** The page the release notes are read on. */
export const WHATS_NEW_URL = '/whats-new'

/**
 * The newest release this build has notes for, or `''` when it has none.
 *
 * A build constant of its own, not read off the bundled notes: the sidebar
 * asks on every page, and must not pull the notes into the first bundle to
 * learn one version.
 */
export const latestNotedVersion: string =
  import.meta.env.TEMPS_RELEASE_NOTES_VERSION ?? ''

/**
 * The newest release whose notes this browser has opened.
 *
 * Kept in the browser, like the update banner's dismissal: it is a reading
 * mark, not a setting, and a second device showing the mark once more is
 * the right answer there.
 */
export const SEEN_VERSION_KEY = 'temps-whats-new-seen'

const listeners = new Set<() => void>()

/**
 * The mark storage refused to keep (blocked, full): the notes were opened,
 * so they are read for the rest of this visit.
 */
let unsaved: string | null = null

export function readSeenVersion(): string | null {
  if (unsaved !== null) return unsaved
  try {
    return localStorage.getItem(SEEN_VERSION_KEY)
  } catch {
    // Storage can be unavailable (private mode, disabled): nothing was seen.
    return null
  }
}

/** Record that the notes up to `version` were opened. */
export function markSeenVersion(version: string): void {
  if (!version || readSeenVersion() === version) return
  try {
    localStorage.setItem(SEEN_VERSION_KEY, version)
    unsaved = null
  } catch {
    // Without storage the mark returns on the next load.
    unsaved = version
  }
  for (const listener of listeners) listener()
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener)
  // Another tab opening the notes clears the mark in this one too.
  const onStorage = (event: StorageEvent) => {
    if (event.key === null || event.key === SEEN_VERSION_KEY) listener()
  }
  window.addEventListener('storage', onStorage)
  return () => {
    listeners.delete(listener)
    window.removeEventListener('storage', onStorage)
  }
}

/** The last-seen release, re-rendering when it changes. */
export function useSeenVersion(): string | null {
  return useSyncExternalStore(subscribe, readSeenVersion, () => null)
}

/**
 * Take `latest` as already known when this browser has no reading mark yet.
 *
 * Nothing is news to someone who just arrived: on a new installation, or the
 * first time a browser opens the console, the release that is running is
 * simply the product. The mark it leaves is what a later upgrade is compared
 * with, which is when there is something to announce.
 */
export function recordBaseline(latest: string): void {
  if (!latest || readSeenVersion() !== null) return
  markSeenVersion(latest)
}

/**
 * Record the baseline once the console shell is up. Called from the shell,
 * not from the sidebar entry: on a phone the sidebar is not mounted until it
 * is opened, and the mark must not wait for that.
 */
export function useWhatsNewBaseline(latest: string = latestNotedVersion): void {
  useEffect(() => {
    recordBaseline(latest)
  }, [latest])
}

/**
 * Whether there are release notes the reader has not opened: `latest` is
 * the newest release this build has notes for, `''` when it has none.
 *
 * A browser with no mark yet (`seen` is `null`) has nothing unread: see
 * `recordBaseline`.
 */
export function hasUnseenNotes(latest: string, seen: string | null): boolean {
  return latest !== '' && seen !== null && latest !== seen
}
