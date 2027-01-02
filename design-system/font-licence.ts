// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

/** What the build hands a plugin to add a file to its output. */
type Emitter = {
  emitFile(file: { type: 'asset'; fileName: string; source: Uint8Array }): unknown
}

/**
 * The sandbox imports `web/src/globals.css`, so its build bundles the Geist
 * fonts the console serves. Their licence (SIL Open Font License 1.1) asks for
 * its text with every copy, so the build carries it next to them, as the
 * console's own build does.
 *
 * Kept free of Vite imports so the console's tests can run it
 * (`web/src/globals.test.ts`) without the sandbox's dependencies installed.
 */
export const fontLicence = () => ({
  name: 'temps-font-licence',
  apply: 'build' as const,
  generateBundle(this: Emitter) {
    this.emitFile({
      type: 'asset',
      fileName: 'assets/geist-OFL.txt',
      source: readFileSync(
        fileURLToPath(new URL('../web/src/fonts/geist/OFL.txt', import.meta.url)),
      ),
    })
  },
})
