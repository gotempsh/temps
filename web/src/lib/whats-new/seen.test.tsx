// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { act, cleanup, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { refuseStorage } from '@/test/refuse-storage'
import {
  SEEN_VERSION_KEY,
  hasUnseenNotes,
  markSeenVersion,
  readSeenVersion,
  recordBaseline,
  useSeenVersion,
  useWhatsNewBaseline,
} from './seen'

installBrowserWindow()
beforeEach(() => localStorage.clear())
afterEach(cleanup)

describe('hasUnseenNotes', () => {
  test('is true once a release newer than the one last seen is running', () => {
    expect(hasUnseenNotes('0.3.0', '0.2.0')).toBe(true)
    expect(hasUnseenNotes('0.3.0', '0.3.0')).toBe(false)
  })

  test('is false for a browser with no reading mark: a new installation', () => {
    expect(hasUnseenNotes('0.3.0', null)).toBe(false)
  })

  test('is false for a build without notes, whatever was seen', () => {
    expect(hasUnseenNotes('', null)).toBe(false)
    expect(hasUnseenNotes('', '0.3.0')).toBe(false)
  })
})

describe('markSeenVersion', () => {
  test('records the version for the next read', () => {
    expect(readSeenVersion()).toBeNull()
    markSeenVersion('0.3.0')
    expect(readSeenVersion()).toBe('0.3.0')
    expect(localStorage.getItem(SEEN_VERSION_KEY)).toBe('0.3.0')
  })

  test('records nothing for a build without notes', () => {
    markSeenVersion('')
    expect(localStorage.getItem(SEEN_VERSION_KEY)).toBeNull()
  })

  test('reads as never seen, and does not throw, when storage is unavailable', () => {
    const restore = refuseStorage({ reads: true })
    try {
      expect(readSeenVersion()).toBeNull()
      expect(() => markSeenVersion('0.3.0')).not.toThrow()
      // The notes were opened: they are read for the rest of the visit.
      expect(readSeenVersion()).toBe('0.3.0')
    } finally {
      restore()
    }
    // A write storage takes replaces the mark this visit kept in memory.
    markSeenVersion('0.3.1')
    expect(localStorage.getItem(SEEN_VERSION_KEY)).toBe('0.3.1')
  })
})

describe('recordBaseline', () => {
  test('takes the running release as known on first sight', () => {
    recordBaseline('0.3.0')
    expect(readSeenVersion()).toBe('0.3.0')
    expect(hasUnseenNotes('0.3.0', readSeenVersion())).toBe(false)
    // The upgrade after it is what gets announced.
    expect(hasUnseenNotes('0.4.0', readSeenVersion())).toBe(true)
  })

  test('never moves a mark that is already there', () => {
    markSeenVersion('0.2.0')
    recordBaseline('0.3.0')
    expect(readSeenVersion()).toBe('0.2.0')
  })

  test('records nothing for a build without notes', () => {
    recordBaseline('')
    expect(readSeenVersion()).toBeNull()
  })
})

describe('useWhatsNewBaseline', () => {
  function Shell({ latest }: { latest: string }) {
    useWhatsNewBaseline(latest)
    return null
  }

  test('records the baseline when the shell mounts, and keeps it across an upgrade', () => {
    render(<Shell latest="0.3.0" />)
    expect(readSeenVersion()).toBe('0.3.0')
    cleanup()
    render(<Shell latest="0.4.0" />)
    expect(readSeenVersion()).toBe('0.3.0')
  })
})

describe('useSeenVersion', () => {
  function Probe() {
    return <output>{useSeenVersion() ?? 'none'}</output>
  }

  test('re-renders when the notes are opened here or in another tab', () => {
    const view = render(<Probe />)
    expect(view.getByRole('status').textContent).toBe('none')

    act(() => markSeenVersion('0.3.0'))
    expect(view.getByRole('status').textContent).toBe('0.3.0')

    act(() => {
      localStorage.setItem(SEEN_VERSION_KEY, '0.4.0')
      window.dispatchEvent(
        new StorageEvent('storage', { key: SEEN_VERSION_KEY })
      )
    })
    expect(view.getByRole('status').textContent).toBe('0.4.0')
  })
})

test('opening the notes clears the mark for the visit even when storage refuses the write', () => {
  localStorage.setItem(SEEN_VERSION_KEY, '0.2.0')
  const restore = refuseStorage()
  try {
    expect(hasUnseenNotes('0.3.0', readSeenVersion())).toBe(true)
    markSeenVersion('0.3.0')
    expect(hasUnseenNotes('0.3.0', readSeenVersion())).toBe(false)
    // Storage still holds the older mark: it returns on the next load.
    expect(localStorage.getItem(SEEN_VERSION_KEY)).toBe('0.2.0')
  } finally {
    restore()
  }
  // The next write that storage takes is the one that counts again.
  markSeenVersion('0.4.0')
  expect(localStorage.getItem(SEEN_VERSION_KEY)).toBe('0.4.0')
  expect(readSeenVersion()).toBe('0.4.0')
})
