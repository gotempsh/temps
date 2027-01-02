// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

export type ReplayLibrary = Pick<typeof import("./replayLibrary"), "record" | "pack">;

/**
 * Load the session-replay library when a recording really starts. Bundlers
 * turn the dynamic import into a separate chunk. The light CDN script replaces
 * this whole module, because a classic script has no bundler to do it
 * (`analytics-browser/scripts/build-light.mjs`).
 */
export function loadReplayLibrary(): Promise<ReplayLibrary> {
  return import("./replayLibrary");
}
