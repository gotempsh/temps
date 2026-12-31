// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What Temps sends to the external screenshot API and what it expects back,
 * shown under its URL. The URL is called as it is written.
 */
export function ExternalScreenshotNote() {
  return (
    <p id="screenshot-external-note" className="text-sm text-muted-foreground">
      Temps sends this address a POST with a JSON body: <code>url</code>,{' '}
      <code>width</code>, <code>height</code> and <code>full_page</code>. The
      answer must be JSON with <code>success</code> set to true and the picture
      in <code>image</code>, encoded as base64. Before each picture Temps checks
      that the same address followed by <code>/health</code> answers without an
      error.
    </p>
  )
}
