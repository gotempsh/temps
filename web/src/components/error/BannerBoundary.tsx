// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReactNode } from 'react'
import { ErrorBoundary } from './ErrorBoundary'

/**
 * Around each app-wide banner. A banner is extra information above every page,
 * so one that throws disappears and is logged; it never replaces the page.
 */
export function BannerBoundary({
  name,
  children,
}: {
  /** Names the banner in the log. */
  name: string
  children: ReactNode
}) {
  return (
    <ErrorBoundary
      fallback={() => null}
      onError={(error, errorInfo) => {
        console.error(`[App] ${name} error caught by boundary:`, error)
        console.error('[App] Component stack:', errorInfo.componentStack)
      }}
    >
      {children}
    </ErrorBoundary>
  )
}
