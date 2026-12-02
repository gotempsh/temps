// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** An image and the plugin it belongs to, to start the form with. */
export interface PluginImageChoice {
  image: string
  /** The plugin's name, which its service is named after. */
  name?: string
}

export const PLUGINS_URL = '/settings/plugins'
export const ADD_PLUGIN_URL = '/settings/plugins/new'
/** Where adding a plugin ends: the list it is now in. */
export const ADDED_PLUGIN_URL = '/settings/plugins?tab=running'

// What one page hands the next travels in the navigation's state and not in
// the address: a link from elsewhere cannot fill the form with an image.

function field(state: unknown, key: string): unknown {
  return typeof state === 'object' && state !== null
    ? (state as Record<string, unknown>)[key]
    : undefined
}

/** The state that opens the add page on the image a listing offers. */
export function offeredImageState(choice: PluginImageChoice) {
  return { pluginImage: { image: choice.image, name: choice.name } }
}

/** The image the page was opened on, or undefined. */
export function offeredImage(state: unknown): PluginImageChoice | undefined {
  const offered = field(state, 'pluginImage')
  const image = field(offered, 'image')
  const name = field(offered, 'name')
  if (typeof image !== 'string') return undefined
  return { image, name: typeof name === 'string' ? name : undefined }
}

/** The state that asks the list for the permissions of a plugin just added. */
export function addedPluginState(name: string) {
  return { addedPlugin: name }
}

/** The plugin that was just added, or null. */
export function addedPlugin(state: unknown): string | null {
  const name = field(state, 'addedPlugin')
  return typeof name === 'string' && name !== '' ? name : null
}
