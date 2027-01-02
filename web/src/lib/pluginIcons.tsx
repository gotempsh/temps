// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Bot, Puzzle, type LucideIcon } from 'lucide-react'
import { forwardRef, useSyncExternalStore } from 'react'
import { loadWithRetry } from './load-with-retry'

type IconSet = Record<string, LucideIcon>

/** Names resolved without the full set: the fallback and the console's own. */
const BUILT_IN: IconSet = { Puzzle, Bot }

let iconSet: IconSet | undefined
let pending: Promise<void> | undefined
const listeners = new Set<() => void>()

/** Downloads the full icon set. A failure leaves the fallback in place. */
export function loadPluginIconSet(
  load: () => Promise<{ icons: IconSet }> = () => import('./plugin-icon-set')
): Promise<void> {
  if (iconSet) return Promise.resolve()
  pending ??= loadWithRetry(load)
    .then(({ icons }) => {
      iconSet = icons
      listeners.forEach((listener) => listener())
    })
    .catch((error: unknown) => {
      // The next icon to appear asks for the set again.
      console.warn('[plugins] Icons could not be downloaded:', error)
    })
    .finally(() => {
      pending = undefined
    })
  return pending
}

function subscribe(listener: () => void) {
  listeners.add(listener)
  void loadPluginIconSet()
  return () => {
    listeners.delete(listener)
  }
}

/**
 * `chart-column` → `ChartColumn`: manifests use Lucide's kebab-case names, the
 * library exports them in PascalCase.
 */
function toPascalCase(name: string): string {
  return name
    .split('-')
    .map((segment) => segment.charAt(0).toUpperCase() + segment.slice(1))
    .join('')
}

/** Own keys only: a plugin may name its icon anything, `constructor` too. */
function lookUp(icons: IconSet, name: string): LucideIcon | undefined {
  const key = [toPascalCase(name), name].find((key) =>
    Object.prototype.hasOwnProperty.call(icons, key)
  )
  return key === undefined ? undefined : icons[key]
}

/** One component per name, so a list that re-renders keeps its icons. */
const resolved = new Map<string, LucideIcon>()

/**
 * The icon a plugin names (kebab-case, lowercase or PascalCase), as a
 * component. The full icon set is downloaded the first time one is shown;
 * until then, and for a name Lucide does not have, it draws the Puzzle icon at
 * the same size, so nothing moves when the real one arrives.
 */
export function resolvePluginIcon(name: string): LucideIcon {
  const builtIn = lookUp(BUILT_IN, name)
  if (builtIn) return builtIn

  const known = resolved.get(name)
  if (known) return known

  const PluginIcon: LucideIcon = forwardRef((props, ref) => {
    const icons = useSyncExternalStore(subscribe, () => iconSet)
    const Icon = (icons && lookUp(icons, name)) ?? Puzzle
    return <Icon ref={ref} {...props} />
  })
  PluginIcon.displayName = `PluginIcon(${name})`
  resolved.set(name, PluginIcon)
  return PluginIcon
}
