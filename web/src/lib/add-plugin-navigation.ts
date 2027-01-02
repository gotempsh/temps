// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  isPluginDatabaseEngine,
  type PluginDatabaseEngine,
} from './plugin-image'

/** An image and the plugin it belongs to, to start the form with. */
export interface PluginImageChoice {
  image: string
  /** The plugin's name, which its service is named after. */
  name?: string
  /** The engine the plugin keeps its data in, which the form starts on. */
  database?: PluginDatabaseEngine
}

export const PLUGINS_URL = '/settings/plugins'
export const ADD_PLUGIN_URL = '/settings/plugins/new'
/** The list of the plugins that were added. */
export const RUNNING_PLUGINS_URL = '/settings/plugins?tab=running'

/** What a plugin asks for and what it is allowed. */
export function pluginPermissionsUrl(name: string): string {
  return `${PLUGINS_URL}/${encodeURIComponent(name)}/permissions`
}

/** The update a plugin waits for. */
export function pluginUpdateUrl(name: string): string {
  return `${PLUGINS_URL}/${encodeURIComponent(name)}/update`
}

/** The prompt that gives a coding agent a plugin's tools. */
export function pluginConnectUrl(name: string): string {
  return `${PLUGINS_URL}/${encodeURIComponent(name)}/connect`
}

// What one page hands the next travels in the navigation's state and not in
// the address: a link from elsewhere cannot fill the form with an image.

function field(state: unknown, key: string): unknown {
  return typeof state === 'object' && state !== null
    ? (state as Record<string, unknown>)[key]
    : undefined
}

/** The state that opens the add page on the image a listing offers. */
export function offeredImageState(choice: PluginImageChoice) {
  return {
    pluginImage: {
      image: choice.image,
      name: choice.name,
      database: choice.database,
    },
  }
}

/** The image the page was opened on, or undefined. */
export function offeredImage(state: unknown): PluginImageChoice | undefined {
  const offered = field(state, 'pluginImage')
  const image = field(offered, 'image')
  const name = field(offered, 'name')
  const database = field(offered, 'database')
  if (typeof image !== 'string') return undefined
  return {
    image,
    name: typeof name === 'string' ? name : undefined,
    database: isPluginDatabaseEngine(database) ? database : undefined,
  }
}
