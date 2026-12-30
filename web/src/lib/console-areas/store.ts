// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useSyncExternalStore } from 'react'
import {
  EVERYTHING,
  parseConsoleAreas,
  withArea,
  type ConsoleAreas,
} from './areas'

/**
 * Which areas this browser's menus list.
 *
 * Kept in the browser, like the theme: it changes what one reader's menus
 * show and nothing about the server, so it needs no permission and a second
 * device starts from the full console. A browser that never chose lists
 * every area, which is what the console did before there was a choice.
 */
export const CONSOLE_AREAS_KEY = 'temps-console-areas'

const listeners = new Set<() => void>()

/**
 * The choice storage refused to keep (blocked, full): it still applies
 * until the page reloads, so a switch never does nothing.
 */
let unsaved: string | null = null

function readRaw(): string | null {
  if (unsaved !== null) return unsaved
  try {
    return localStorage.getItem(CONSOLE_AREAS_KEY)
  } catch {
    // Storage can be unavailable (private mode, disabled): nothing chosen.
    return null
  }
}

// `useSyncExternalStore` needs the same object for the same stored text.
let cached: { raw: string | null; areas: ConsoleAreas | null } = {
  raw: null,
  areas: null,
}

/** The stored choice, or `null` when this browser never made one. */
export function readStoredConsoleAreas(): ConsoleAreas | null {
  const raw = readRaw()
  if (raw === cached.raw) return cached.areas
  let areas: ConsoleAreas | null = null
  if (raw !== null) {
    try {
      areas = parseConsoleAreas(JSON.parse(raw))
    } catch {
      // Not JSON: treated as never chosen.
      areas = null
    }
  }
  cached = { raw, areas }
  return areas
}

/** What the menus list: the stored choice, or everything. */
export function readConsoleAreas(): ConsoleAreas {
  return readStoredConsoleAreas() ?? EVERYTHING
}

export function writeConsoleAreas(areas: ConsoleAreas): void {
  const raw = JSON.stringify({ base: areas.base, except: areas.except })
  try {
    localStorage.setItem(CONSOLE_AREAS_KEY, raw)
    unsaved = null
  } catch {
    // Without storage the choice lasts until the page reloads.
    unsaved = raw
  }
  for (const listener of listeners) listener()
}

/** Switch one area on or off, keeping the rest of the choice. */
export function setAreaOn(id: string, on: boolean): void {
  const current = readConsoleAreas()
  const next = withArea(current, id, on)
  if (next !== current) writeConsoleAreas(next)
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener)
  // A choice made in another tab applies to this one too.
  const onStorage = (event: StorageEvent) => {
    if (event.key === null || event.key === CONSOLE_AREAS_KEY) listener()
  }
  window.addEventListener('storage', onStorage)
  return () => {
    listeners.delete(listener)
    window.removeEventListener('storage', onStorage)
  }
}

/** What the menus list, re-rendering when the choice changes. */
export function useConsoleAreas(): ConsoleAreas {
  return useSyncExternalStore(subscribe, readConsoleAreas, () => EVERYTHING)
}

/** Whether this browser has chosen, re-rendering when it does. */
export function useHasChosenConsoleAreas(): boolean {
  return useSyncExternalStore(
    subscribe,
    () => readStoredConsoleAreas() !== null,
    () => false
  )
}
