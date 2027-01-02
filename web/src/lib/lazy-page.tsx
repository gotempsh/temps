// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  lazy,
  Suspense,
  useState,
  type ComponentProps,
  type ComponentType,
  type ReactNode,
} from 'react'
import { PageLoadBoundary } from '@/components/error/PageLoadBoundary'
import { PageLoadFailure } from '@/components/error/PageLoadFailure'
import { loadWithRetry } from './load-with-retry'

// As in `React.lazy`: the props are those of whatever component is given.
export type AnyComponent = ComponentType<any>

export type LazyPage<C extends AnyComponent> = ComponentType<
  ComponentProps<C>
> & {
  /**
   * Starts the download before the page is shown, so it does not wait for
   * whatever has to happen first. Resolves to whether it arrived and never
   * rejects: opening the page asks for the file again and reports a failure.
   */
  preload: () => Promise<boolean>
}

/**
 * When a failure nobody saw is forgotten. A page on screen reports its failure
 * at once and its boundary replaces the failed `React.lazy`; a page left while
 * it was downloading has no boundary to do it. Not replaced right away: a page
 * about to report the failure would start another download instead.
 */
const FORGET_FAILURE_MS = 1000

/**
 * `React.lazy` for a part of the console that is downloaded when it is shown.
 *
 * The difference is what happens when the download fails. `React.lazy`
 * remembers the failure for as long as the tab lives, so "Try again" can only
 * show the same error. Here the failure stays inside the page (the sidebar,
 * the header and the tabs around it keep working), a retry asks for the file
 * again, and so does coming back to the page later.
 *
 * With a `fallback` the page shows it in its own place while downloading;
 * without one it suspends to the nearest `Suspense` above it.
 */
export function lazyPage<C extends AnyComponent>(
  load: () => Promise<{ default: C }>,
  { fallback }: { fallback?: ReactNode } = {}
): LazyPage<C> {
  let loaded: C | undefined
  let pending: Promise<{ default: C }> | undefined

  const start = () => {
    pending ??= loadWithRetry(load).then(
      (module) => {
        loaded = module.default
        return module
      },
      (error: unknown) => {
        pending = undefined
        throw error
      }
    )
    return pending
  }

  // Only a view that was told of the failure is replaced. One that was not (the
  // download was a preload) can still ask for the file, and replacing it while
  // a page waits for it would start that page's download over, each time.
  const createView = () => {
    const created = lazy(() => {
      const download = start()
      download.catch(() => {
        setTimeout(() => {
          if (view === created) view = createView()
        }, FORGET_FAILURE_MS)
      })
      return download
    })
    return created
  }

  let view = createView()

  function Page(props: ComponentProps<C>) {
    // Once downloaded, rendered as if it had been imported normally: not even
    // one frame of the fallback. Chosen once per mount: another component here
    // would remount the page and lose what was typed in it.
    const [View] = useState<AnyComponent>(() => loaded ?? view)
    return <View {...props} />
  }

  function LazyPage(props: ComponentProps<C>) {
    const page = <Page {...props} />
    return (
      <PageLoadBoundary
        fallback={(retry) => <PageLoadFailure retry={retry} />}
        onLoadFailure={() => {
          view = createView()
        }}
      >
        {fallback === undefined ? (
          page
        ) : (
          <Suspense fallback={fallback}>{page}</Suspense>
        )}
      </PageLoadBoundary>
    )
  }

  return Object.assign(LazyPage, {
    preload: () =>
      start().then(
        () => true,
        () => false
      ),
  })
}
