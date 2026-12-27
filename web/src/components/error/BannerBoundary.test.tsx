// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { BannerBoundary } from './BannerBoundary'

installBrowserWindow()
afterEach(cleanup)

function BrokenBanner(): never {
  throw new TypeError("Cannot read properties of undefined (reading 'length')")
}

test('a banner that throws hides itself and leaves the page and the other banners', () => {
  const logged = spyOn(console, 'error').mockImplementation(() => {})
  try {
    const view = render(
      <>
        <BannerBoundary name="BrokenBanner">
          <BrokenBanner />
        </BannerBoundary>
        <BannerBoundary name="DiskSpaceAlert">
          <p>Disk almost full</p>
        </BannerBoundary>
        <main>Projects</main>
      </>
    )
    expect(view.container.textContent).toBe('Disk almost fullProjects')
    // Hidden from the page, not from whoever looks for the cause.
    expect(
      logged.mock.calls.some(([message]) =>
        String(message).includes('BrokenBanner error caught by boundary')
      )
    ).toBe(true)
  } finally {
    logged.mockRestore()
  }
})
