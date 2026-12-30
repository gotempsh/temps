// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { cleanup, render, within } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import type { ReleaseNotes } from '@/lib/whats-new/changelog'
import {
  SEEN_VERSION_KEY,
  markSeenVersion,
  readSeenVersion,
} from '@/lib/whats-new/seen'
import { installBrowserWindow } from '@/test/dom'
import { WhatsNew } from './WhatsNew'

installBrowserWindow()
beforeEach(() => localStorage.clear())
afterEach(cleanup)

const RELEASES: ReleaseNotes[] = [
  {
    version: '0.3.0',
    date: '2026-03-02',
    changes: {
      added: [
        { text: 'Resend captured emails', scopes: ['email'], pr: 12 },
        { text: 'Run `temps run` anywhere', scopes: [] },
        {
          text: 'Follow an image and deploy it when it changes',
          scopes: ['deployments'],
          pr: 13,
        },
      ],
      security: [{ text: 'Refuse a replayed sign-in', scopes: ['auth'] }],
      fixed: [
        {
          text: 'Remove plugin publish: push a tag instead.',
          scopes: ['cli'],
          pr: 15,
          breaking: true,
        },
        { text: 'Keep the requested page', scopes: ['web'] },
      ],
    },
  },
  {
    version: '0.2.0',
    date: '2026-02-01',
    changes: { added: [{ text: 'Share git connections', scopes: ['git'] }] },
  },
  {
    version: '0.1.0',
    date: '2026-01-01',
    changes: { fixed: [{ text: 'Show real load errors', scopes: ['web'] }] },
  },
]

function mount(
  releases: readonly ReleaseNotes[] = RELEASES,
  runningVersion = 'v0.3.0'
) {
  return render(
    <MemoryRouter initialEntries={['/whats-new']}>
      <BreadcrumbProvider>
        <WhatsNew releases={releases} runningVersion={runningVersion} />
      </BreadcrumbProvider>
    </MemoryRouter>
  )
}

const release = (view: ReturnType<typeof mount>, version: string) =>
  within(
    view.container.querySelector<HTMLElement>(`[data-release="${version}"]`)!
  )

test('lists each release newest first, with its day and what it holds', () => {
  const view = mount()
  expect(view.getByRole('heading', { level: 1 }).textContent).toBe("What's new")
  expect(
    view.getAllByRole('heading', { level: 2 }).map((h) => h.textContent)
  ).toEqual(['v0.3.0', 'v0.2.0', 'v0.1.0'])
  const newest = view.container.querySelector('[data-release="0.3.0"]')!
  expect(newest.textContent).toContain('3 added · 1 security fix · 2 fixes')
  expect(newest.textContent).toContain('2026')
})

test('groups what was added by where it is used, each group linking there', () => {
  const added = within(
    mount().container.querySelector<HTMLElement>(
      '[data-release="0.3.0"] [data-kind="added"]'
    )!
  )
  expect(
    added.getAllByRole('heading', { level: 4 }).map((h) => h.textContent)
  ).toEqual(['Deployments1', 'Email1', 'Everything else1'])
  expect(
    added.getByRole('link', { name: 'Open Projects' }).getAttribute('href')
  ).toBe('/projects')
  expect(
    added.getByRole('link', { name: 'Open Email' }).getAttribute('href')
  ).toBe('/email')
  // An area with no page of its own offers no link.
  expect(added.getAllByRole('link', { name: /^Open / })).toHaveLength(2)
})

test('links a change to its pull request and sets what it quotes as code', () => {
  const view = release(mount(), '0.3.0')
  expect(
    view
      .getByRole('link', { name: 'Pull request 12 (opens in a new tab)' })
      .getAttribute('href')
  ).toBe('https://github.com/gotempsh/temps/pull/12')
  expect(view.getByText('temps run').tagName).toBe('CODE')
})

test('puts what needs a change on upgrade above the rest of the release', () => {
  const view = mount()
  const notice = within(
    release(view, '0.3.0').getByText('Needs a change when you upgrade')
      .parentElement!
  )
  expect(
    notice.getByText('Remove plugin publish: push a tag instead.')
  ).toBeTruthy()
  // No other release has one.
  expect(view.getAllByText('Needs a change when you upgrade')).toHaveLength(1)
})

test('keeps the fixes of a release folded behind their count', () => {
  const fixed = mount().container.querySelector<HTMLDetailsElement>(
    '[data-release="0.3.0"] [data-kind="fixed"]'
  )!
  expect(fixed.tagName).toBe('DETAILS')
  expect(fixed.open).toBe(false)
  expect(fixed.querySelector('summary')!.textContent).toBe('2 fixes')
  expect(fixed.textContent).toContain('Keep the requested page')
})

test('marks nothing new on a browser with no reading mark, and records the newest as read', () => {
  // A new installation: every release listed is simply the product.
  const view = mount()
  expect(view.queryByText('New')).toBeNull()
  expect(readSeenVersion()).toBe('0.3.0')
})

test('marks every release above the one last read, and opens them', () => {
  markSeenVersion('0.1.0')
  const view = mount()
  expect(release(view, '0.3.0').getByText('New')).toBeTruthy()
  expect(release(view, '0.2.0').getByText('New')).toBeTruthy()
  expect(release(view, '0.1.0').queryByText('New')).toBeNull()
  // Unread releases are open; the one already read is folded.
  expect(
    view.container.querySelector('[data-release="0.2.0"] > details')
  ).toBeNull()
  const read = view.container.querySelector<HTMLDetailsElement>(
    '[data-release="0.1.0"] > details'
  )!
  expect(read.open).toBe(false)
  expect(read.querySelector('summary')!.textContent).toBe('Show changes')
  expect(localStorage.getItem(SEEN_VERSION_KEY)).toBe('0.3.0')
})

test('marks nothing new once the newest was read, and says which release runs', () => {
  markSeenVersion('0.3.0')
  const view = mount(RELEASES, 'v0.2.0')
  expect(view.queryByText('New')).toBeNull()
  expect(release(view, '0.2.0').getByText('Running')).toBeTruthy()
  expect(release(view, '0.3.0').queryByText('Running')).toBeNull()
  // The running release is open even though it is not the newest.
  expect(
    view.container.querySelector('[data-release="0.2.0"] > details')
  ).toBeNull()
})

test('names no release as running for a nightly build, and says where its own changes are', () => {
  const view = mount(RELEASES, 'v0.3.0-nightly.20260305.abc1234')
  expect(view.queryByText('Running')).toBeNull()
  const note = view.container.querySelector('[data-running-build]')
  expect(note?.textContent).toContain(
    'This server runs v0.3.0-nightly.20260305.abc1234, which is newer than these notes.'
  )
  expect(note?.querySelector('a')?.getAttribute('href')).toBe(
    'https://github.com/gotempsh/temps/releases/tag/v0.3.0-nightly.20260305.abc1234'
  )
})

test('says nothing more when the running build is one of the releases, or is not a published one', () => {
  for (const running of ['v0.3.0', '0.2.0', 'dev', '', undefined]) {
    const view = mount(RELEASES, running)
    expect(view.container.querySelector('[data-running-build]')).toBeNull()
    cleanup()
  }
})

test('links to every release and to the page of each one', () => {
  const view = mount()
  expect(
    view.getByRole('link', { name: /All releases/ }).getAttribute('href')
  ).toBe('https://github.com/gotempsh/temps/releases')
  expect(
    view
      .getByRole('link', {
        name: 'Release page of v0.2.0 (opens in a new tab)',
      })
      .getAttribute('href')
  ).toBe('https://github.com/gotempsh/temps/releases/tag/v0.2.0')
})

test('says so when the build has no notes, links to the published ones, and records nothing', () => {
  const view = mount([])
  expect(view.getByText('No release notes in this build')).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Open releases' }).getAttribute('href')
  ).toBe('https://github.com/gotempsh/temps/releases')
  expect(view.queryAllByRole('heading', { level: 2 })).toHaveLength(0)
  expect(readSeenVersion()).toBeNull()
})
