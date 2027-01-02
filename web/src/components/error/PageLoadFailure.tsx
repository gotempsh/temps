// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Stands where a page (or the part of one) would be when its code did not
 * arrive. Reloading is the way out after an upgrade: the tab was opened by the
 * previous release, whose files the server no longer has.
 *
 * Plain markup: it is also what the entry shows when the console itself could
 * not be downloaded, so it must not need anything that is downloaded later.
 */
export function PageLoadFailure({ retry }: { retry: () => void }) {
  const button =
    'inline-flex h-9 items-center justify-center rounded-md px-4 text-sm font-medium'
  return (
    <div
      role="alert"
      className="flex h-full min-h-[240px] flex-col items-center justify-center gap-4 p-6 text-center"
    >
      <div className="space-y-1">
        <p className="font-medium">This page could not be loaded</p>
        <p className="text-sm text-muted-foreground">
          Check your connection. If Temps was just updated, reload the page.
        </p>
      </div>
      <div className="flex flex-wrap justify-center gap-2">
        <button
          type="button"
          onClick={retry}
          className={`${button} bg-primary text-primary-foreground hover:bg-primary/90`}
        >
          Try again
        </button>
        <button
          type="button"
          onClick={() => window.location.reload()}
          className={`${button} border bg-background hover:bg-accent hover:text-accent-foreground`}
        >
          Reload page
        </button>
      </div>
    </div>
  )
}
