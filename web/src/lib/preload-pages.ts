// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

interface Preloadable {
  /** Resolves to whether the page arrived. */
  preload: () => Promise<boolean>
}

/** Lets the page that was just opened finish its own requests first. */
const SETTLE_MS = 3000

/** The user asked the browser to spend as little data as it can. */
function savesData(): boolean {
  const { connection } = navigator as Navigator & {
    connection?: { saveData?: boolean }
  }
  return connection?.saveData === true
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

/** The browser's next idle moment; the next tick where it cannot tell. */
const idle = () =>
  new Promise<void>((resolve) => {
    if (typeof window.requestIdleCallback === 'function') {
      window.requestIdleCallback(() => resolve(), { timeout: 5000 })
    } else {
      setTimeout(resolve, 0)
    }
  })

/**
 * Downloads `pages` one after another while the browser has nothing better to
 * do, once `current` (the page being shown) is there.
 *
 * It makes the next page open at once, and it is what lets a tab that is open
 * during an upgrade keep working: the new release no longer serves the files
 * the old one was built from, so a page not downloaded by then cannot be.
 *
 * Returns a function that stops it after the page being downloaded.
 */
export function preloadInBackground(
  current: Preloadable | undefined,
  pages: readonly Preloadable[],
  settleMs = SETTLE_MS
): () => void {
  let stopped = savesData()
  const run = async () => {
    await current?.preload()
    await sleep(settleMs)
    for (const page of pages) {
      if (stopped) return
      await idle()
      if (stopped) return
      // Offline, or a release without these files: the rest would fail too.
      if (!(await page.preload())) return
    }
  }
  if (!stopped) void run()
  return () => {
    stopped = true
  }
}
