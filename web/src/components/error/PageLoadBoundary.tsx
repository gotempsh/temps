// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Component, type ReactNode } from 'react'
import { PageLoadError } from '@/lib/load-with-retry'

interface PageLoadBoundaryProps {
  children: ReactNode
  /** Shown instead of the children when their code could not be downloaded. */
  fallback: (retry: () => void) => ReactNode
  /** Called once per failure, before the fallback can offer a retry. */
  onLoadFailure?: () => void
}

/**
 * Catches a {@link PageLoadError} and nothing else: an error the page itself
 * throws goes on to the boundary above, as if this one were not there.
 */
export class PageLoadBoundary extends Component<
  PageLoadBoundaryProps,
  { error: unknown }
> {
  state: { error: unknown } = { error: null }

  static getDerivedStateFromError(error: unknown) {
    return { error }
  }

  componentDidCatch(error: unknown) {
    if (!(error instanceof PageLoadError)) return
    console.error('[App] A page could not be downloaded:', error)
    this.props.onLoadFailure?.()
  }

  retry = () => this.setState({ error: null })

  render() {
    const { error } = this.state
    if (error === null) return this.props.children
    if (!(error instanceof PageLoadError)) throw error
    return this.props.fallback(this.retry)
  }
}
