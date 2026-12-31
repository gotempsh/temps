// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/// <reference types="@rsbuild/core/types" />

interface ImportMetaEnv {
  readonly TEMPS_VERSION: string
  /**
   * Release notes read from the repository's CHANGELOG.md when the console
   * was built (`rsbuild.config.ts`). Absent outside a console build.
   */
  readonly TEMPS_RELEASE_NOTES?: import('./lib/whats-new/changelog').ReleaseNotes[]
  /** The newest release `TEMPS_RELEASE_NOTES` covers, `''` when it has none. */
  readonly TEMPS_RELEASE_NOTES_VERSION?: string
}

interface ImportMeta {
  readonly env: ImportMetaEnv
}
