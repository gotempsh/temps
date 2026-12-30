// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReleaseNotes } from './changelog'

/**
 * The release notes this build of the console was made with, newest first.
 * Empty when the console was built without the repository's changelog.
 *
 * Import this from the "What's new" page only. The build writes every note
 * into this module, and the page is loaded on demand: anything the first
 * bundle imports from here would carry the notes to every page.
 */
export const bundledReleaseNotes: readonly ReleaseNotes[] =
  import.meta.env.TEMPS_RELEASE_NOTES ?? []
